//! Source SQLite compatibility, based on upstream
//! `persistence/sqlite/_schema_ddl.py` and `_store/messages.py`.
//!
//! Original databases are opened only with `std::fs::File` for reading. SQLite
//! receives a private, stable copy of the database and optional WAL, so it cannot
//! migrate the source or create/update a source `-shm` file.
use super::*;
use mercury_engine::{Entry, Status, ToolCall, Turn};
use rusqlite::{Connection, OpenFlags, types::ValueRef};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    io::Read,
    time::{Duration, SystemTime},
};
use tempfile::TempDir;

pub(super) const ARCHIVE: &str = "upstream-source.json";
pub(super) const LEGACY_ARCHIVE: &str = "hermes-source.json";

/// Locate the immutable source rows for an imported chat, including older libraries.
pub fn upstream_archive_path(directory: &Path) -> PathBuf {
    let current = directory.join(ARCHIVE);
    if matches!(current.try_exists(), Ok(false)) { directory.join(LEGACY_ARCHIVE) } else { current }
}

mod apply;
mod attachments;
mod lineage;
use lineage::{Lineage, Origin};
#[cfg(test)]
mod lineage_tests;
mod memory;
mod preview;
mod routines;
mod settings;
mod stage;
pub use apply::ProfileImportReport;
pub use preview::messaging::MessagingPackageStatus;
pub use preview::{Disposition, ImportPreview, PreviewItem, PreviewKind, ProfileReview, preview_upstream_profile};

const MAX_MESSAGES: usize = 20_000;
const MAX_TRANSCRIPT_BYTES: usize = 64 * 1024 * 1024;
const MAX_SNAPSHOT_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_SESSIONS: usize = 100_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpstreamSession {
    pub id: String,
    pub title: String,
    pub model: Option<String>,
    pub source: String,
    pub cwd: Option<PathBuf>,
    pub started_at: f64,
    pub last_activity_at: f64,
    pub message_count: u64,
    pub archived: bool,
    pub hidden: bool,
    pub parent_session_id: Option<String>,
    pub end_reason: Option<String>,
    /// Original selected column values. Listing reads metadata only;
    /// `read_session` retains every original column in its archive.
    pub raw: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpstreamMessage {
    pub id: i64,
    pub session_id: String,
    pub role: String,
    /// Decodes the upstream `\0json:` sentinel without interpreting ordinary strings.
    pub content: Value,
    pub tool_call_id: Option<String>,
    pub tool_calls: Value,
    pub tool_name: Option<String>,
    pub timestamp: f64,
    pub active: bool,
    pub compacted: bool,
    pub display_metadata: Value,
    /// Every original column, including inactive messages and reasoning fields.
    /// SQLite BLOB values use an explicit `$sqlite_blob_hex` wrapper.
    pub raw: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpstreamArchive {
    pub version: u32,
    pub database: PathBuf,
    pub upstream_session_id: String,
    pub imported_at: String,
    pub schema_version: Option<i64>,
    pub sessions: Vec<UpstreamSession>,
    pub messages: Vec<UpstreamMessage>,
}

#[derive(Debug, Clone)]
pub struct ImportReport {
    pub session: SessionSummary,
    pub imported_messages: usize,
    pub archive_path: PathBuf,
    pub already_imported: bool,
    pub warnings: Vec<String>,
}

/// A bounded summary for large selections. Repeated conversion warnings appear once.
#[derive(Clone, Default, Serialize)]
pub struct BatchImportReport {
    pub imported: usize,
    pub already_imported: usize,
    pub failed: usize,
    pub first_failure: Option<String>,
    pub warnings: BTreeSet<String>,
}

enum ImportMode<'a> {
    Single,
    Batch,
    Profile {
        attachments: &'a BTreeMap<String, String>,
        remap_existing: bool,
    },
}

/// A manual, immutable snapshot of one user-selected upstream `state.db`.
///
/// Opening this handle neither discovers nor automatically imports conversations.
/// Keep the handle for the listing/picker and import the selected rows explicitly.
pub struct UpstreamHistory {
    database: PathBuf,
    connection: Connection,
    _snapshot: TempDir,
    session_columns: HashSet<String>,
}

impl UpstreamHistory {
    pub fn open(path: &Path) -> Result<Self> {
        let database = fs::canonicalize(path).context("Choose an existing upstream state.db file")?;
        ensure!(
            database.is_file(),
            "The upstream database path must be a file"
        );
        let snapshot = stable_snapshot(&database)?;
        let connection = Connection::open_with_flags(
            snapshot.path().join("state.db"),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .context("Could not open the read-only upstream database snapshot")?;
        connection.busy_timeout(Duration::from_secs(2))?;
        connection.set_limit(
            rusqlite::limits::Limit::SQLITE_LIMIT_LENGTH,
            MAX_TRANSCRIPT_BYTES as i32,
        )?;
        connection.execute_batch("PRAGMA query_only = ON; PRAGMA trusted_schema = OFF;")?;
        let session_columns = table_columns(&connection, "sessions")?;
        let message_columns = table_columns(&connection, "messages")?;
        for column in ["id", "started_at", "source"] {
            ensure!(
                session_columns.contains(column),
                "Unsupported upstream schema: sessions.{column} is missing"
            );
        }
        for column in ["id", "session_id", "role", "content"] {
            ensure!(
                message_columns.contains(column),
                "Unsupported upstream schema: messages.{column} is missing"
            );
        }
        Ok(Self {
            database,
            connection,
            _snapshot: snapshot,
            session_columns,
        })
    }

    pub fn database(&self) -> &Path {
        &self.database
    }

    /// Files to protect before opening an import destination. A committed chat
    /// may still live only in the WAL. Use the same resolved path as the snapshot.
    pub fn source_files(&self) -> Result<Vec<PathBuf>> {
        let mut files = vec![self.database.clone()];
        for suffix in ["-wal", "-shm", "-journal"] {
            let path = sidecar(&self.database, suffix);
            if path.try_exists()? {
                files.push(path);
            }
        }
        Ok(files)
    }

    /// All physical session rows, newest first. Compression segments are combined
    /// when imported; archived/hidden rows remain labeled for the caller's picker.
    pub fn sessions(&self) -> Result<Vec<UpstreamSession>> {
        self.session_metadata(None)
    }

    fn session_metadata(&self, mut origins: Option<&mut HashMap<String, Origin>>) -> Result<Vec<UpstreamSession>> {
        // Only the lineage reader inspects model_config. Never copy it or
        // system prompts into the picker or the profile preview.
        let fields: Vec<_> = [
            "id",
            "title",
            "model",
            "source",
            "created_source",
            "cwd",
            "started_at",
            "ended_at",
            "last_activity_at",
            "message_count",
            "archived",
            "hidden",
            "parent_session_id",
            "end_reason",
        ]
        .into_iter()
        .filter(|field| self.session_columns.contains(*field))
        .collect();
        let config = if origins.is_some() && self.session_columns.contains("model_config") {
            ", model_config"
        } else {
            ""
        };
        let mut statement = self.connection.prepare(&format!(
            "SELECT {}{config} FROM sessions LIMIT ?1",
            fields.join(", ")
        ))?;
        let names: Vec<_> = fields.into_iter().map(str::to_owned).collect();
        let mut rows = statement.query([MAX_SESSIONS as i64 + 1])?;
        let mut sessions = Vec::new();
        let mut bytes = 0;
        while let Some(row) = rows.next()? {
            ensure!(
                sessions.len() < MAX_SESSIONS,
                "This database contains more than {MAX_SESSIONS} sessions; use a smaller upstream export"
            );
            let raw = row_map(row, &names)?;
            bytes += serde_json::to_vec(&raw)?.len();
            ensure!(
                bytes <= MAX_TRANSCRIPT_BYTES,
                "This history has more than 64 MiB of session metadata; use a smaller upstream backup"
            );
            let session = parse_session(raw)?;
            if let Some(index) = &mut origins {
                let model = if config.is_empty() { None } else { row.get_ref(names.len())?.as_str().ok() };
                index.insert(session.id.clone(), Origin::read(&session, model));
            }
            sessions.push(session);
        }
        // Sort the bounded metadata alone, never the potentially large model configuration.
        sessions.sort_by(|a, b| b.started_at.total_cmp(&a.started_at).then_with(|| b.id.cmp(&a.id)));
        Ok(sessions)
    }

    /// Reads the selected conversation and its compression lineage into a
    /// lossless archive. No provider connection or tool execution takes place.
    pub fn read_session(&self, id: &str) -> Result<UpstreamArchive> {
        ensure!(
            !id.is_empty() && id.len() <= 4096,
            "Invalid upstream session identifier"
        );
        let sessions = self.lineage(id)?;
        let mut messages = vec![];
        let mut bytes = 0;
        for session in &sessions {
            let mut statement = self
                .connection
                .prepare("SELECT * FROM messages WHERE session_id = ?1 ORDER BY id ASC LIMIT ?2")?;
            let names = statement
                .column_names()
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>();
            let mut rows =
                statement.query(rusqlite::params![session.id, MAX_MESSAGES as i64 + 1])?;
            while let Some(row) = rows.next()? {
                ensure!(
                    messages.len() < MAX_MESSAGES,
                    "This conversation exceeds the {MAX_MESSAGES} message import limit; use a smaller upstream export"
                );
                let raw = row_map(row, &names)?;
                bytes += serde_json::to_vec(&raw)?.len();
                ensure!(
                    bytes <= MAX_TRANSCRIPT_BYTES,
                    "This conversation exceeds the 64 MiB import limit; use a smaller upstream export"
                );
                messages.push(parse_message(raw)?);
            }
        }
        let schema_version = self
            .connection
            .query_row("SELECT version FROM schema_version LIMIT 1", [], |row| {
                row.get(0)
            })
            .ok();
        Ok(UpstreamArchive {
            version: 1,
            database: self.database.clone(),
            upstream_session_id: id.to_owned(),
            imported_at: now(),
            schema_version,
            sessions,
            messages,
        })
    }

    fn session(&self, id: &str) -> Result<Option<UpstreamSession>> {
        let mut statement = self
            .connection
            .prepare("SELECT * FROM sessions WHERE id = ?1")?;
        let names = statement
            .column_names()
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let mut rows = statement.query([id])?;
        rows.next()?
            .map(|row| row_map(row, &names).and_then(parse_session))
            .transpose()
    }

    fn lineage(&self, id: &str) -> Result<Vec<UpstreamSession>> {
        let selected = self
            .session(id)?
            .context("The selected upstream conversation no longer exists")?;
        if !self.session_columns.contains("parent_session_id")
            || !self.session_columns.contains("end_reason")
        {
            return Ok(vec![selected]);
        }
        let mut chain = vec![selected];
        let mut seen = HashSet::from([id.to_owned()]);
        loop {
            let child = chain.last().unwrap();
            let Some(parent_id) = child.parent_session_id.as_deref() else {
                break;
            };
            let Some(parent) = self.session(parent_id)? else {
                break;
            };
            if !Origin::of(child).continues(Origin::of(&parent)) {
                break;
            }
            ensure!(
                chain.len() < 1000 && seen.insert(parent.id.clone()),
                "Invalid or excessively deep upstream compression lineage"
            );
            chain.push(parent);
        }
        chain.reverse();
        // Continue from the selected segment. Match upstream's preferred child:
        // compression-ended child, then open child, then newest closed child.
        while chain.last().unwrap().end_reason.as_deref() == Some("compression") {
            let parent = chain.last().unwrap();
            let origin = Origin::of(parent);
            let mut statement = self
                .connection
                .prepare("SELECT * FROM sessions WHERE parent_session_id = ?1")?;
            let names = statement
                .column_names()
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>();
            let mut rows = statement.query([&parent.id])?;
            let mut children = vec![];
            while let Some(row) = rows.next()? {
                ensure!(
                    children.len() < MAX_SESSIONS,
                    "This session has too many compression children to import safely"
                );
                let child = parse_session(row_map(row, &names)?)?;
                if Origin::of(&child).continues(origin) {
                    children.push(child);
                }
            }
            children.sort_by(lineage::preferred_child);
            let Some(child) = children.into_iter().next() else {
                break;
            };
            ensure!(
                chain.len() < 1000 && seen.insert(child.id.clone()),
                "Invalid or excessively deep upstream compression lineage"
            );
            chain.push(child);
        }
        Ok(chain)
    }
}

impl Library {
    /// Explicitly copy one selected upstream conversation into native storage.
    /// Source cwd is provenance only; a workspace is used only when selected by
    /// the caller. Reimporting a segment from the same database is idempotent.
    pub fn import_upstream(
        &self,
        source: &UpstreamHistory,
        id: &str,
        project_id: Option<&str>,
    ) -> Result<ImportReport> {
        self.copy_upstream(source, id, project_id, ImportMode::Single).map(|(report, _)| report)
    }

    /// Copy selected conversation tips from one snapshot, without changing the active chat.
    /// Each copy commits independently so a bad transcript cannot block the remaining chats.
    pub fn import_upstream_batch<'a>(
        &self,
        source: &UpstreamHistory,
        tips: impl IntoIterator<Item = &'a str>,
        project_id: Option<&str>,
    ) -> BatchImportReport {
        let mut batch = BatchImportReport::default();
        for id in tips {
            match self.copy_upstream(source, id, project_id, ImportMode::Batch) {
                Ok((report, _)) if report.already_imported => batch.already_imported += 1,
                Ok((report, _)) => {
                    batch.imported += 1;
                    batch.warnings.extend(report.warnings);
                }
                Err(error) => {
                    batch.failed += 1;
                    batch.first_failure.get_or_insert_with(|| format!("{id}: {error:#}"));
                }
            }
        }
        batch
    }

    fn copy_upstream(
        &self,
        source: &UpstreamHistory,
        id: &str,
        project_id: Option<&str>,
        mode: ImportMode<'_>,
    ) -> Result<(ImportReport, HashSet<String>)> {
        let (attachment_plan, remap_existing) = match mode {
            ImportMode::Profile { attachments, remap_existing } => (Some(attachments), remap_existing),
            _ => (None, false),
        };
        let archive = source.read_session(id)?;
        let (mut history, imported_messages, mut warnings) = convert_history(&archive);
        let title = archive
            .sessions
            .iter()
            .rev()
            .find(|session| !session.title.is_empty())
            .map(|session| session.title.as_str());
        let mut record = self.new_record(project_id, title, SessionSource::Upstream {
            database: source.database.clone(), session_id: id.to_owned(), imported_at: archive.imported_at.clone(),
        });
        self.holding_catalog(|| {
            let mut workspace_lock = None;
            let previous = self.locked_catalog(true, |catalog| {
                self.discard_interrupted_import(catalog)?;
                if let Some(id) = project_id { ensure_project(catalog, id)?; }
                let upstream_ids: HashSet<_> = archive.sessions.iter().map(|session| session.id.as_str()).collect();
                if let Some(existing) = catalog.sessions.iter_mut().find(|session| matches!(&session.source,
                    SessionSource::Upstream { database, session_id, .. } if database == &source.database && upstream_ids.contains(session_id.as_str()))) {
                    let directory = self.checked_directory(&existing.id)?;
                    let archive_path = upstream_archive_path(&directory);
                    let prev: UpstreamArchive = serde_json::from_reader(File::open(&archive_path)
                        .context("Could not open the previous upstream archive")?)
                        .context("Could not read the previous upstream archive")?;
                    let added_messages = count_new_visible_messages(&prev, &archive)?;
                    if added_messages > 0 {
                        let (store, mut native_history) = mercury_engine::ConversationWriter::open(&directory)
                            .context("Close the imported chat before updating it with new upstream messages")?;
                        let mut delta_history = History::default();
                        let has_changes = merge_upstream_delta(
                            &prev,
                            &history,
                            &mut native_history,
                            &mut delta_history,
                        )?;
                        if has_changes {
                            let mut copied = match attachment_plan {
                                Some(plan) => attachments::already_captured(&directory, plan)?,
                                None => HashSet::new(),
                            };
                            if let Some(plan) = attachment_plan {
                                let root = source.database.parent().context("upstream database has no profile folder")?;
                                copied.extend(attachments::capture(root, &directory, &mut delta_history, plan, &mut warnings)?);
                            }
                            native_history.turns.extend(delta_history.turns);
                            store.save(&native_history)?;
                            let target_archive = directory.join(ARCHIVE);
                            atomic_json(&target_archive, &archive)?;
                            if remap_existing {
                                existing.project_id = project_id.map(str::to_owned);
                            }
                            existing.source = SessionSource::Upstream {
                                database: source.database.clone(),
                                session_id: id.to_owned(),
                                imported_at: archive.imported_at.clone(),
                            };
                            advance_recency(existing, &archive);
                            let report = ImportReport {
                                session: self.summary(existing),
                                imported_messages: added_messages,
                                archive_path: target_archive,
                                already_imported: false,
                                warnings: std::mem::take(&mut warnings),
                            };
                            return Ok(Some((report, copied)));
                        }
                    }

                    if remap_existing && existing.project_id.as_deref() != project_id {
                        let lock = OpenOptions::new().read(true).write(true).create(true).truncate(false)
                            .open(directory.join("session.lock"))?;
                        lock.try_lock_exclusive().context("Close the imported chat before changing its workspace")?;
                        workspace_lock = Some(lock);
                        existing.project_id = project_id.map(str::to_owned);
                    }
                    let copied = match attachment_plan {
                        Some(plan) => attachments::already_captured(&directory, plan)?,
                        None => HashSet::new(),
                    };
                    let report = ImportReport {
                        session: self.summary(existing),
                        imported_messages: 0,
                        archive_path,
                        already_imported: true,
                        warnings: vec!["This upstream conversation has already been imported. The existing native copy was retained.".to_owned()],
                    };
                    return Ok(Some((report, copied)));
                }

                // Reserve before mkdir. Keep the catalog lock until publication.
                ensure!(!self.root.join("sessions").join(&record.id).try_exists()?, "Import directory already exists");
                catalog.pending_import = Some(record.id.clone());
                Ok(None)
            })?;
            if let Some(report) = previous {
                return Ok(report);
            }

            lineage::preserve_recency(&mut record, &archive);
            if record.title == "New chat" && let Some(title) = title_from_history(&history) {
                record.title = title;
            }
            let mut created = false;
            let result = self.locked_catalog(true, |catalog| {
                let directory = self.create_directory_tracked(&record.id, &mut created)?;
                let archive_path = directory.join(ARCHIVE);
                let captured = match attachment_plan {
                    Some(plan) => {
                        let root = source.database.parent().context("upstream database has no profile folder")?;
                        attachments::capture(root, &directory, &mut history, plan, &mut warnings)?
                    }
                    None => HashSet::new(),
                };
                atomic_json(&archive_path, &archive)?;
                mercury_engine::create_conversation(&directory, &history)?;
                // Publication and cancellation of cleanup are one catalog transaction.
                catalog.pending_import = None;
                if !matches!(mode, ImportMode::Batch) {
                    catalog.active_session = Some(record.id.clone());
                    catalog.selected_project = record.project_id.clone();
                }
                let report = ImportReport {
                    session: self.summary(&record), imported_messages, archive_path, already_imported: false, warnings,
                };
                catalog.sessions.push(record);
                Ok((report, captured))
            });
            if let Err(error) = &result {
                self.locked_catalog(true, |catalog| {
                    if created {
                        self.discard_interrupted_import(catalog)?;
                    } else {
                        catalog.pending_import = None;
                    }
                    Ok(())
                }).with_context(|| format!("Could not clean up failed import: {error:#}"))?;
            }
            result
        })
    }

    fn discard_interrupted_import(&self, catalog: &mut Catalog) -> Result<()> {
        let Some(id) = catalog.pending_import.take() else { return Ok(()) };
        ensure!(
            safe_id(&id) && !catalog.sessions.iter().any(|chat| chat.id == id)
                && !catalog.unavailable.iter().any(|(_, chat)| chat.id == id),
            "Invalid unfinished import"
        );
        let directory = self.root.join("sessions").join(&id);
        mercury_engine::delete_conversation(&directory)?;
        if directory.try_exists()? {
            fs::remove_dir_all(self.checked_directory(&id)?)
                .context("Close files in the unfinished chat and retry the import")?;
        }
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Stamp {
    len: u64,
    modified: SystemTime,
    #[cfg(unix)]
    inode: u64,
}

fn stamp(path: &Path) -> Result<Option<Stamp>> {
    match fs::metadata(path) {
        Ok(metadata) => {
            ensure!(
                metadata.is_file(),
                "Expected a regular upstream database or WAL file"
            );
            #[cfg(unix)]
            use std::os::unix::fs::MetadataExt;
            Ok(Some(Stamp {
                len: metadata.len(),
                modified: metadata.modified()?,
                #[cfg(unix)]
                inode: metadata.ino(),
            }))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    name.into()
}

fn stable_snapshot(database: &Path) -> Result<TempDir> {
    let wal = sidecar(database, "-wal");
    let journal = sidecar(database, "-journal");
    for _ in 0..3 {
        let before = (stamp(database)?, stamp(&wal)?, stamp(&journal)?);
        ensure!(before.0.is_some(), "The upstream database disappeared");
        // A nonzero journal header means uncommitted main-file pages may need
        // recovery. Never copy those into a supposedly clean snapshot.
        if let Some(state) = &before.2
            && state.len > 0
        {
            let mut header = [0u8; 8];
            let count = File::open(&journal)?.read(&mut header)?;
            ensure!(
                count < 8 || header == [0; 8],
                "upstream has an active rollback journal. Close upstream cleanly and retry the import"
            );
        }
        let bytes = before
            .0
            .as_ref()
            .map_or(0, |stamp| stamp.len)
            .saturating_add(before.1.as_ref().map_or(0, |stamp| stamp.len));
        ensure!(
            bytes <= MAX_SNAPSHOT_BYTES,
            "This upstream database and WAL exceed the 4 GiB snapshot limit; use a smaller backup"
        );
        let snapshot = tempfile::Builder::new()
            .prefix("mercury-readonly-import-")
            .tempdir()?;
        // File::open is always read-only. Do not use SQLite's source connection:
        // even SQLITE_OPEN_READ_ONLY may update/create WAL shared-memory files.
        copy_readonly(database, &snapshot.path().join("state.db"))?;
        if before.1.is_some()
            && let Err(error) = copy_readonly(&wal, &snapshot.path().join("state.db-wal"))
        {
            if stamp(&wal)?.is_none() {
                continue;
            }
            return Err(error);
        }
        if before != (stamp(database)?, stamp(&wal)?, stamp(&journal)?) {
            continue;
        }
        let mut header = [0u8; 16];
        File::open(snapshot.path().join("state.db"))?
            .read_exact(&mut header)
            .context("This file is not a SQLite database")?;
        ensure!(
            &header == b"SQLite format 3\0",
            "This file is not a SQLite database"
        );
        return Ok(snapshot);
    }
    bail!(
        "upstream history changed during the snapshot. Finish the active turn or close the source app and retry"
    )
}

fn copy_readonly(source: &Path, destination: &Path) -> Result<()> {
    let mut source =
        File::open(source).context("Could not read the selected upstream history file")?;
    let mut destination = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(destination)?;
    std::io::copy(&mut source, &mut destination)?;
    Ok(())
}

fn table_columns(connection: &Connection, table: &str) -> Result<HashSet<String>> {
    let (kind, sql): (String, String) = connection
        .query_row(
            "SELECT type, sql FROM sqlite_schema WHERE name = ?1",
            [table],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .with_context(|| {
            format!("This is not a supported upstream history database: {table} is missing")
        })?;
    ensure!(
        kind == "table" && !sql.to_ascii_uppercase().contains("CREATE VIRTUAL TABLE"),
        "The upstream {table} object must be a regular SQLite table"
    );
    let storage_kind: String = connection.query_row(
        "SELECT type FROM pragma_table_list WHERE schema = 'main' AND name = ?1",
        [table],
        |row| row.get(0),
    )?;
    ensure!(
        storage_kind == "table",
        "The upstream {table} object must not be a virtual or shadow table"
    );
    // `table` is one of two hard-coded names, never caller-controlled SQL.
    let mut statement = connection.prepare(&format!("PRAGMA table_info({table})"))?;
    Ok(statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<_>>()?)
}

fn row_map(row: &rusqlite::Row<'_>, names: &[String]) -> Result<BTreeMap<String, Value>> {
    names.iter().enumerate().map(|(index, name)| {
        let value = match row.get_ref(index)? {
            ValueRef::Null => Value::Null,
            ValueRef::Integer(value) => Value::from(value),
            ValueRef::Real(value) if name == "timestamp" && !value.is_finite() => json!({"$sqlite_real": value.to_string()}),
            ValueRef::Real(value) => { ensure!(value.is_finite(), "The upstream database contains a non-finite numeric value"); Value::from(value) },
            ValueRef::Text(value) => Value::String(std::str::from_utf8(value).context("The upstream database contains invalid UTF-8 text")?.to_owned()),
            ValueRef::Blob(value) => json!({"$sqlite_blob_hex": value.iter().map(|byte| format!("{byte:02x}")).collect::<String>()}),
        };
        Ok((name.clone(), value))
    }).collect()
}

fn text(raw: &BTreeMap<String, Value>, key: &str) -> Option<String> {
    raw.get(key).and_then(Value::as_str).map(str::to_owned)
}
fn number(raw: &BTreeMap<String, Value>, key: &str) -> f64 {
    raw.get(key).and_then(Value::as_f64).unwrap_or(0.0)
}
fn flag(raw: &BTreeMap<String, Value>, key: &str, default: bool) -> bool {
    raw.get(key)
        .and_then(Value::as_i64)
        .map_or(default, |value| value != 0)
}
fn parse_session(raw: BTreeMap<String, Value>) -> Result<UpstreamSession> {
    let id = text(&raw, "id").context("An upstream session has no text identifier")?;
    let started_at = number(&raw, "started_at");
    Ok(UpstreamSession {
        id,
        title: text(&raw, "title").unwrap_or_default(),
        model: text(&raw, "model"),
        source: text(&raw, "source").unwrap_or_default(),
        cwd: text(&raw, "cwd")
            .filter(|text| !text.is_empty())
            .map(PathBuf::from),
        started_at,
        last_activity_at: number(&raw, "last_activity_at")
            .max(number(&raw, "ended_at"))
            .max(started_at),
        message_count: raw
            .get("message_count")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        archived: flag(&raw, "archived", false),
        hidden: flag(&raw, "hidden", false),
        parent_session_id: text(&raw, "parent_session_id"),
        end_reason: text(&raw, "end_reason"),
        raw,
    })
}

fn decode_json_field(value: &Value) -> Value {
    value
        .as_str()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_else(|| value.clone())
}

fn decode_display_metadata(value: &Value) -> Value {
    let decoded = decode_json_field(value);
    let decoded = decode_json_field(&decoded);
    if decoded.is_object() { decoded } else { Value::Null }
}

fn decode_content(value: &Value) -> Value {
    value
        .as_str()
        .and_then(|text| text.strip_prefix("\0json:"))
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_else(|| value.clone())
}

fn parse_message(raw: BTreeMap<String, Value>) -> Result<UpstreamMessage> {
    Ok(UpstreamMessage {
        id: raw
            .get("id")
            .and_then(Value::as_i64)
            .context("An upstream message has no integer identifier")?,
        session_id: text(&raw, "session_id")
            .context("An upstream message has no session identifier")?,
        role: text(&raw, "role").context("An upstream message has no role")?,
        content: decode_content(raw.get("content").unwrap_or(&Value::Null)),
        tool_call_id: text(&raw, "tool_call_id"),
        tool_calls: decode_json_field(raw.get("tool_calls").unwrap_or(&Value::Null)),
        tool_name: text(&raw, "tool_name"),
        timestamp: number(&raw, "timestamp"),
        active: flag(&raw, "active", true),
        compacted: flag(&raw, "compacted", false),
        display_metadata: decode_display_metadata(raw.get("display_metadata").unwrap_or(&Value::Null)),
        raw,
    })
}

fn child_rank(session: &UpstreamSession) -> u8 {
    if session.end_reason.as_deref() == Some("compression") {
        0
    } else if session.raw.get("ended_at").is_none_or(Value::is_null) {
        1
    } else {
        2
    }
}

fn legacy_identity(message: &UpstreamMessage) -> String {
    if message_time(message).is_none() {
        return format!("row:{}", message.id);
    }
    format!(
        "legacy:{}",
        json!([
            message.role,
            message.content,
            message.timestamp,
            message.tool_call_id,
            message.tool_calls
        ])
    )
}

fn message_uid(message: &UpstreamMessage) -> Option<&str> {
    message
        .raw
        .get("message_uid")
        .and_then(Value::as_str)
        .filter(|uid| !uid.is_empty())
}

// A stored display identity and durable UIDs are independent aliases: a
// rewritten copy can retain a UID while acquiring a new display identity.
fn removal_aliases(message: &UpstreamMessage) -> Vec<String> {
    let mut aliases = Vec::new();
    if let Some(value) = message
        .raw
        .get("display_identity")
        .filter(|value| !value.is_null())
    {
        aliases.push(format!("display:{value}"));
    }
    if let Some(uid) = message_uid(message) {
        aliases.push(format!("uid:{uid}"));
    }
    if let Some(value) = message.raw.get("absorbed_message_uids") {
        if let Some(uids) = decode_json_field(value).as_array() {
            aliases.extend(
                uids.iter()
                    .filter_map(Value::as_str)
                    .filter(|uid| !uid.is_empty())
                    .map(|uid| format!("uid:{uid}")),
            );
        }
    }
    if aliases.is_empty() {
        aliases.push(legacy_identity(message));
    }
    aliases
}

fn visible_messages(archive: &UpstreamArchive) -> Vec<&UpstreamMessage> {
    // Resolve tombstones by global row id; lineage order need not match id order.
    // Legacy tombstones bridge rows where at least one copy lacks a display identity.
    #[derive(Default)]
    struct LegacyRemoval {
        any: Option<i64>,
        missing_display: Option<i64>,
    }
    let mut aliases: HashMap<String, i64> = HashMap::new();
    let mut legacy: HashMap<String, LegacyRemoval> = HashMap::new();
    for message in archive
        .messages
        .iter()
        .filter(|m| !m.active && !m.compacted)
    {
        for alias in removal_aliases(message) {
            let id = aliases.entry(alias).or_insert(message.id);
            *id = (*id).max(message.id);
        }
        let removal = legacy.entry(legacy_identity(message)).or_default();
        removal.any = Some(removal.any.map_or(message.id, |id| id.max(message.id)));
        if message
            .raw
            .get("display_identity")
            .is_none_or(Value::is_null)
        {
            removal.missing_display = Some(
                removal
                    .missing_display
                    .map_or(message.id, |id| id.max(message.id)),
            );
        }
    }
    if !aliases.is_empty() {
        for message in archive.messages.iter().filter(|m| m.active || m.compacted) {
            for alias in removal_aliases(message) {
                if aliases.get(&alias).is_some_and(|id| message.id > *id) {
                    aliases.remove(&alias);
                }
            }
            if let Some(removal) = legacy.get_mut(&legacy_identity(message)) {
                if removal.any.is_some_and(|id| message.id > id) {
                    removal.any = None;
                }
                if removal.missing_display.is_some_and(|id| message.id > id) {
                    removal.missing_display = None;
                }
            }
        }
    }
    let mut representatives: HashMap<String, (usize, &UpstreamMessage)> = HashMap::new();
    for (index, message) in archive.messages.iter().enumerate() {
        if !(message.active || message.compacted)
            || message
                .display_metadata
                .get("model_only")
                .is_some_and(|value| value == true || value == 1)
        {
            continue;
        }
        let identity = if let Some(value) = message
            .raw
            .get("display_identity")
            .filter(|value| !value.is_null())
        {
            format!("display:{value}")
        } else if let Some(uid) = message_uid(message) {
            format!("uid:{uid}")
        } else {
            legacy_identity(message)
        };
        match representatives.get_mut(&identity) {
            Some((_, current)) if (message.active, message.id) > (current.active, current.id) => {
                *current = message
            }
            None => {
                representatives.insert(identity, (index, message));
            }
            _ => {}
        }
    }
    let mut messages: Vec<_> = representatives
        .into_values()
        .filter(|(_, message)| {
            if aliases.is_empty() && legacy.is_empty() {
                return true;
            }
            let legacy_removed = legacy
                .get(&legacy_identity(message))
                .is_some_and(|removal| {
                    // A display-identified tombstone can bridge to an
                    // identity-less row, but content alone cannot override a
                    // live row's durable UID. Old copies without display IDs
                    // can still receive different UIDs during backfill.
                    if message_uid(message).is_none()
                        && message
                            .raw
                            .get("display_identity")
                            .is_none_or(Value::is_null)
                    {
                        removal.any.is_some()
                    } else {
                        removal.missing_display.is_some()
                    }
                });
            !legacy_removed
                && !removal_aliases(message)
                    .iter()
                    .any(|alias| aliases.contains_key(alias))
        })
        .collect();
    messages.sort_by_key(|(index, _)| *index);
    messages.into_iter().map(|(_, message)| message).collect()
}

fn content_text(content: &Value, warnings: &mut HashSet<String>) -> String {
    match content {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts.iter().filter_map(|part| {
            if let Some(text) = part.get("text").and_then(Value::as_str) { Some(text.to_owned()) }
            else { warnings.insert("Image/audio references and structured messages are preserved in upstream-source.json. The native conversation imports text parts; linked attachment files stay at their original paths.".to_owned()); None }
        }).collect::<Vec<_>>().join("\n"),
        _ => {
            warnings.insert("Structured content is preserved in upstream-source.json and shown as JSON in the native conversation.".to_owned());
            content.to_string()
        },
    }
}

fn message_time(message: &UpstreamMessage) -> Option<i64> {
    let nanos = Duration::try_from_secs_f64(message.timestamp).ok()?.as_nanos();
    i64::try_from(nanos).ok().filter(|nanos| *nanos > 0)
}

fn convert_history(archive: &UpstreamArchive) -> (History, usize, Vec<String>) {
    let mut history = History::default();
    let mut warnings = HashSet::new();
    let messages = visible_messages(archive);
    let count = messages.len();
    for message in messages {
        let model = archive
            .sessions
            .iter()
            .find(|session| session.id == message.session_id)
            .and_then(|session| session.model.clone())
            .unwrap_or_else(|| "imported-upstream".to_owned());
        let text = content_text(&message.content, &mut warnings);
        if message_time(message).is_none() {
            warnings.insert("Some original message dates are unavailable; those messages use the import date.".to_owned());
        }
        if message.role == "user" {
            if text.trim().is_empty() {
                warnings.insert("An upstream user message has no text; its complete original content is retained in upstream-source.json.".to_owned());
            }
            history.turns.push(Turn { context: String::new(),
                attachments: vec![],
                prompt: text,
                model,
                entries: vec![],
                status: Status::Complete,
                message_times: vec![message_time(message)],
            });
            continue;
        }
        if !matches!(message.role.as_str(), "assistant" | "tool" | "function") {
            warnings.insert("System and non-chat rows are preserved in upstream-source.json and are not installed as native runtime instructions.".to_owned());
            continue;
        }
        if history.turns.is_empty() {
            history.turns.push(Turn { context: String::new(),
                attachments: vec![],
                prompt: "[Imported upstream conversation begins here]".to_owned(),
                model,
                entries: vec![],
                status: Status::Complete,
                message_times: vec![None],
            });
            warnings.insert("The upstream transcript begins without a user message; a labeled opening turn was added.".to_owned());
        }
        let turn = history.turns.last_mut().unwrap();
        if message.role == "assistant" {
            let mut calls = vec![];
            if let Some(raw_calls) = message.tool_calls.as_array() {
                for (index, call) in raw_calls.iter().enumerate() {
                    let function = call.get("function").unwrap_or(call);
                    let Some(name) = function.get("name").and_then(Value::as_str) else {
                        warnings.insert("Malformed historical tool calls are retained only in upstream-source.json.".to_owned());
                        continue;
                    };
                    let arguments = match function.get("arguments") {
                        Some(Value::String(text)) => text.clone(),
                        Some(value) => value.to_string(),
                        None => "{}".to_owned(),
                    };
                    calls.push(ToolCall {
                        id: call
                            .get("id")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                            .unwrap_or_else(|| format!("imported-{}-{index}", message.id)),
                        name: name.to_owned(),
                        arguments,
                    });
                }
            } else if !message.tool_calls.is_null() {
                warnings.insert(
                    "Malformed historical tool calls are retained only in upstream-source.json."
                        .to_owned(),
                );
            }
            turn.entries.push(Entry::Assistant { continuation: None, text, calls });
        } else {
            warnings.insert("Historical tool results are recorded with approval=false because upstream history does not prove native user approval. Import never executes tools.".to_owned());
            let id = message
                .tool_call_id
                .clone()
                .unwrap_or_else(|| format!("imported-tool-{}", message.id));
            let name = message
                .tool_name
                .clone()
                .or_else(|| {
                    turn.entries.iter().find_map(|entry| match entry {
                        Entry::Assistant { calls, .. } => calls
                            .iter()
                            .find(|call| call.id == id)
                            .map(|call| call.name.clone()),
                        _ => None,
                    })
                })
                .unwrap_or_else(|| "imported_tool".to_owned());
            turn.entries.push(Entry::Tool {
                content: None,
                id,
                name,
                approved: false,
                result: text,
            });
        }
        turn.message_times.push(message_time(message));
    }
    for turn in &mut history.turns {
        if turn.entries.is_empty()
            || matches!(turn.entries.last(), Some(Entry::Assistant { calls, .. }) if !calls.is_empty())
            || matches!(turn.entries.last(), Some(Entry::Tool { .. }))
        {
            turn.status = Status::Interrupted;
        }
    }
    warnings.insert("Upstream provider settings and workspace execution permission are not activated. Select a workspace explicitly before continuing.".to_owned());
    let mut warnings: Vec<_> = warnings.into_iter().collect();
    warnings.sort();
    (history, count, warnings)
}

fn count_new_visible_messages(previous: &UpstreamArchive, current: &UpstreamArchive) -> Result<usize> {
    let old = visible_messages(previous);
    let new = visible_messages(current);
    let seen: HashSet<_> = old.iter().map(|message| message.id).collect();
    let added = new.iter().filter(|message| !seen.contains(&message.id)).count();
    if added > 0 {
        let prefix = new.get(..old.len()).context("Upstream history was shortened before the new messages")?;
        for (a, b) in old.iter().zip(prefix) {
            ensure!(
                (a.id, &a.role, &a.content, a.timestamp, &a.tool_call_id, &a.tool_calls, &a.tool_name, message_uid(a))
                    == (b.id, &b.role, &b.content, b.timestamp, &b.tool_call_id, &b.tool_calls, &b.tool_name, message_uid(b)),
                "Upstream history changed before the new messages; the native chat was left intact"
            );
        }
    }
    Ok(added)
}

// Profile imports may have captured local attachments. Those belong to the native turn.
fn same_imported_turn(native: &Turn, imported: &Turn) -> bool {
    (&native.prompt, &native.message_times, &native.entries, &native.status, &native.model, &native.context)
        == (&imported.prompt, &imported.message_times, &imported.entries, &imported.status, &imported.model, &imported.context)
}

fn merge_upstream_delta(
    previous: &UpstreamArchive,
    current_history: &History,
    native_history: &mut History,
    delta_history: &mut History,
) -> Result<bool> {
    let (prev_history, _, _) = convert_history(previous);
    let count = prev_history.turns.len();
    let mut start = 0;
    let mut updated = false;
    if let Some(old) = prev_history.turns.last() {
        let next = current_history.turns.get(count - 1).context("Upstream turn history changed")?;
        // Earlier imports can leave native turns between two upstream turns.
        let mut matches = native_history.turns.iter().enumerate().skip(count - 1)
            .filter(|(_, turn)| same_imported_turn(turn, old) || same_imported_turn(turn, next));
        if let Some((index, _)) = matches.next() {
            ensure!(matches.next().is_none(), "Cannot identify the imported turn unambiguously");
            start = index + 1;
            if next.entries != old.entries {
                ensure!(next.prompt == old.prompt && next.entries.starts_with(&old.entries)
                    && next.message_times.starts_with(&old.message_times), "Upstream rewrote the last imported turn");
                let target = &mut native_history.turns[index];
                target.entries.clone_from(&next.entries);
                target.message_times.clone_from(&next.message_times);
                target.status.clone_from(&next.status);
                updated = true;
            }
        } else {
            ensure!(next.entries == old.entries, "The imported turn was edited; the native chat was left intact");
            start = count.min(native_history.turns.len());
        }
    }
    let extra = &current_history.turns[count..];
    // The history write may have succeeded before the archive replacement failed.
    let mut remaining = native_history.turns[start..].iter();
    let saved = extra.iter().take_while(|imported| remaining.any(|native| same_imported_turn(native, imported))).count();
    delta_history.turns.extend_from_slice(&extra[saved..]);
    Ok(updated || !extra.is_empty())
}

fn advance_recency(record: &mut SessionRecord, archive: &UpstreamArchive) {
    let mut probe = record.clone();
    lineage::preserve_recency(&mut probe, archive);
    if let Some(last) = probe.last_active {
        record.updated_at = std::mem::take(&mut record.updated_at).max(last.clone());
        record.last_active = record.last_active.take().max(Some(last));
    }
}

#[cfg(test)]
mod removal_projection_tests {
    use super::*;

    fn row(id: i64, content: &str, active: bool, compacted: bool, raw: Value) -> UpstreamMessage {
        UpstreamMessage {
            id,
            session_id: "s".into(),
            role: "user".into(),
            content: json!(content),
            tool_call_id: None,
            tool_calls: Value::Null,
            tool_name: None,
            timestamp: id as f64,
            active,
            compacted,
            display_metadata: Value::Null,
            raw: serde_json::from_value(raw).unwrap(),
        }
    }

    #[test]
    fn removal_aliases_follow_latest_row_id_and_preserve_display_order() {
        let mut legacy_old = row(3, "legacy", true, false, json!({}));
        legacy_old.timestamp = 7.0;
        let mut legacy_removed = row(8, "legacy", false, false, json!({}));
        legacy_removed.timestamp = 7.0;
        let rows = vec![
            row(
                1,
                "display removed",
                true,
                false,
                json!({"display_identity":"a"}),
            ),
            row(
                2,
                "uid removed",
                true,
                false,
                json!({"display_identity":"b", "message_uid":"u"}),
            ),
            legacy_old,
            row(4, "compacted", false, true, json!({"message_uid":"keep"})),
            row(5, "repeat", true, false, json!({"message_uid":"repeat1"})),
            row(6, "repeat", true, false, json!({"message_uid":"repeat2"})),
            row(12, "restored", true, false, json!({"message_uid":"revive"})),
            row(7, "removed", false, false, json!({"display_identity":"a"})),
            legacy_removed,
            row(
                9,
                "rewritten",
                false,
                false,
                json!({"display_identity":"different", "absorbed_message_uids":"[\"u\"]"}),
            ),
            row(
                10,
                "removed before restore",
                false,
                false,
                json!({"message_uid":"revive"}),
            ),
        ];
        let archive = UpstreamArchive {
            version: 1,
            database: PathBuf::new(),
            upstream_session_id: "s".into(),
            imported_at: String::new(),
            schema_version: None,
            sessions: vec![],
            messages: rows,
        };
        let ids: Vec<_> = visible_messages(&archive)
            .iter()
            .map(|row| row.id)
            .collect();
        assert_eq!(ids, vec![4, 5, 6, 12]);
        assert_eq!(archive.messages.len(), 11);
    }
    #[test]
    fn legacy_bridge_handles_backfilled_uids_without_folding_explicit_identities() {
        let mut rows = vec![
            row(1, "backfilled", true, false, json!({"message_uid":"old"})),
            row(2, "backfilled", false, false, json!({"message_uid":"new"})),
            row(
                3,
                "mixed",
                true,
                false,
                json!({"display_identity":"stored"}),
            ),
            row(4, "mixed", false, false, json!({"message_uid":"other"})),
            row(5, "separate", false, false, json!({})),
            row(6, "separate", true, false, json!({"display_identity":"d1"})),
            row(
                7,
                "separate",
                false,
                false,
                json!({"display_identity":"d2"}),
            ),
            row(8, "same timestamp", true, false, json!({"message_uid":"live"})),
            row(
                9,
                "same timestamp",
                true,
                false,
                json!({"display_identity":"deleted", "message_uid":"removed"}),
            ),
            row(
                10,
                "same timestamp",
                false,
                false,
                json!({"display_identity":"deleted", "message_uid":"removed"}),
            ),
            row(
                11,
                "display-only deletion",
                true,
                false,
                json!({"message_uid":"other-live"}),
            ),
            row(
                12,
                "display-only deletion",
                false,
                false,
                json!({"display_identity":"deleted-only"}),
            ),
            row(13, "no stored identity", true, false, json!({})),
            row(
                14,
                "no stored identity",
                false,
                false,
                json!({"display_identity":"backfilled-display"}),
            ),
        ];
        for row in &mut rows {
            row.timestamp = 1.0;
        }
        let archive = UpstreamArchive {
            version: 1,
            database: PathBuf::new(),
            upstream_session_id: "s".into(),
            imported_at: String::new(),
            schema_version: None,
            sessions: vec![],
            messages: rows,
        };
        let ids: Vec<_> = visible_messages(&archive)
            .iter()
            .map(|row| row.id)
            .collect();
        assert_eq!(ids, vec![6, 8, 11]);
    }
}
