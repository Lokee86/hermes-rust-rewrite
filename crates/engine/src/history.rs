use crate::{db, stage_timings::{StageName, stage, time}};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, fs::{self, File, OpenOptions}, path::{Path, PathBuf}};
use tempfile::NamedTempFile;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderContinuation {
    #[serde(alias = "scope")]
    pub(crate) route: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) reasoning_content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) parts: Vec<crate::provider::ResponsePart>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) call_extra_content: BTreeMap<String, Value>,
}

impl ProviderContinuation {
    pub(crate) fn clear_reasoning(continuation: &mut Option<Self>, keep_timing: bool) {
        use crate::provider::ResponsePart;
        if let Some(saved) = continuation {
            saved.reasoning_content.clear();
            saved.call_extra_content.clear();
            saved.parts.retain(|part| match part {
                ResponsePart::Reasoning { .. } | ResponsePart::Checkpoint { .. } => false,
                ResponsePart::Timing { .. } => keep_timing,
                _ => true,
            });
            if saved.parts.is_empty() { *continuation = None; }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum Entry {
    User { text: String },
    Assistant {
        text: String, calls: Vec<ToolCall>,
        #[serde(default, alias = "response_reasoning", skip_serializing_if = "Option::is_none")]
        continuation: Option<ProviderContinuation>,
    },
    Tool {
        id: String, name: String, approved: bool, result: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content: Option<crate::ToolContent>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "state", content = "reason", rename_all = "snake_case")]
pub enum Status { Running, Complete, Interrupted, Failed(String) }

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Turn {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<crate::Attachment>,
    pub prompt: String,
    /// What the prompt's @-references expanded to when it was sent (agent/context_references.py
    /// "--- Attached Context ---"). Frozen with the turn so later rounds resend identical bytes.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub context: String,
    pub model: String,
    pub entries: Vec<Entry>,
    pub status: Status,
    /// Original Unix nanosecond timestamps, with the prompt first and then one slot per entry.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub message_times: Vec<Option<i64>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct History {
    version: u32,
    pub turns: Vec<Turn>,
    /// Stands in for the oldest turns in model requests (context.rs). The turns themselves stay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) summary: Option<Summary>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Summary {
    /// How many leading turns `text` covers.
    pub through: usize,
    pub text: String,
    /// How many times the conversation has been compressed into this summary. Older saves did
    /// not count, and read as 0.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub compressions: u32,
}

fn is_zero(count: &u32) -> bool { *count == 0 }

impl Default for History {
    fn default() -> Self { Self { version: 1, turns: Vec::new(), summary: None } }
}

impl History {
    pub fn clear_provider_continuations(&mut self) {
        for entry in self.turns.iter_mut().flat_map(|turn| &mut turn.entries) {
            if let Entry::Assistant { continuation, .. } = entry { ProviderContinuation::clear_reasoning(continuation, false); }
        }
    }

    /// The summary, unless the chat was rewound to before the turns it covers.
    /// The parts of a transcript permitted as input to a restricted text turn.
    pub fn restrict_to_text(&mut self) {
        self.summary = None;
        self.clear_provider_continuations();
        for turn in &mut self.turns {
            turn.context.clear();
            turn.attachments.clear();
            if !turn.message_times.is_empty() {
                turn.message_times = std::iter::once(turn.message_times.first().copied().flatten())
                    .chain(turn.entries.iter().enumerate()
                        .filter(|(_, entry)| !matches!(entry, Entry::Tool { .. }))
                        .map(|(index, _)| turn.message_times.get(index + 1).copied().flatten()))
                    .collect();
            }
            turn.entries.retain(|entry| !matches!(entry, Entry::Tool { .. }));
            for entry in &mut turn.entries {
                if let Entry::Assistant { calls, .. } = entry {
                    calls.clear();
                }
            }
        }
    }

    pub fn active_summary(&self) -> Option<&Summary> {
        self.summary.as_ref().filter(|summary| summary.through <= self.turns.len())
    }

    /// How many leading turns end at a finished reply: through the newest turn past the summary
    /// whose last entry is a reply with no tool call outstanding. Later turns are a tail the
    /// model has not answered (tool results without a reply, or a message alone). `None` when
    /// no turn past the summary is settled.
    pub(crate) fn settled_turns(&self) -> Option<usize> {
        let start = self.active_summary().map_or(0, |summary| summary.through);
        let settled = |turn: &Turn| matches!(turn.entries.last(), Some(Entry::Assistant { calls, .. }) if calls.is_empty());
        self.turns[start..].iter().rposition(settled).map(|last| start + last + 1)
    }

    /// The conversation through its newest finished reply, without the unanswered tail.
    pub(crate) fn settled_prefix(&self) -> Option<Self> {
        let mut prefix = self.clone();
        prefix.turns.truncate(self.settled_turns()?);
        Some(prefix)
    }

    /// Keep the first `turns` turns and discard private reasoning when history changes.
    /// A summary of removed turns goes with them so it cannot apply when the chat grows again.
    pub fn rewind(&mut self, turns: usize) {
        let shortened = turns < self.turns.len();
        self.turns.truncate(turns);
        if shortened {
            self.clear_provider_continuations();
        }
        if self.active_summary().is_none() {
            self.summary = None;
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub(crate) struct PromptSnapshot {
    pub(crate) system: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) host_system: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) plugin_prompt: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) plugin_references: Vec<crate::plugins::contributions::PinnedReference>,
    pub(crate) tools: Vec<Value>,
    #[serde(default)]
    pub(crate) owners: BTreeMap<String, String>,
}

impl PromptSnapshot {
    /// `base` followed by what the plugins pinned for this conversation, when they pinned any.
    pub(crate) fn with_plugin_prompt(&self, base: &str) -> String {
        let mut system = base.to_owned();
        if !self.plugin_prompt.is_empty() {
            system.push_str("\n\n");
            system.push_str(&self.plugin_prompt);
        }
        system
    }
}

/// Where chats were kept before `mercury.db`. Read until the chat is next opened by its owner.
const LEGACY: &str = "conversation.json";
/// The running turn between two full saves of `LEGACY`.
const LEGACY_CHECKPOINT: &str = "conversation.running.json";

#[derive(Serialize, Deserialize)]
struct Checkpoint {
    /// The full save this belongs to; any other checkpoint is stale.
    revision: u64,
    index: usize,
    turn: Turn,
}

/// The saved conversation.
pub fn read_history(dir: &Path) -> Result<History> {
    Ok(read_record(dir)?.unwrap_or_default().history)
}

/// The original one-conversation build's transcript in `dir`, with its running turn's checkpoint.
pub fn read_original_conversation(dir: &Path) -> Result<Option<History>> {
    Ok(read_legacy(dir)?.map(|record| record.history))
}

/// The saved conversation and the gateway state stored with it.
pub fn read_conversation(dir: &Path) -> Result<(History, Option<Value>)> {
    Ok(saved_conversation(dir)?.unwrap_or_default())
}

/// As `read_conversation`, and whether there is one.
pub fn saved_conversation(dir: &Path) -> Result<Option<(History, Option<Value>)>> {
    Ok(read_record(dir)?.map(|record| (record.history, record.authority)))
}

/// The saved gateway state for a conversation, without decoding its transcript or prompt snapshots.
pub fn saved_authority(dir: &Path) -> Result<Option<Value>> {
    let (root, _) = db::place(dir);
    AuthorityReader::open(&root).read(dir)
}

/// Reads saved gateway state for conversations in one profile through one database connection.
pub struct AuthorityReader {
    root: PathBuf,
    db: Option<rusqlite::Connection>,
}

impl AuthorityReader {
    pub fn open(root: &Path) -> Self {
        Self { root: root.to_owned(), db: None }
    }

    fn database(&mut self) -> Result<Option<&mut rusqlite::Connection>> {
        if self.db.is_none() {
            self.db = db::open_existing(&self.root)?;
        }
        Ok(self.db.as_mut())
    }

    /// The conversation's saved gateway state, without decoding its transcript or prompt snapshots.
    pub fn read(&mut self, dir: &Path) -> Result<Option<Value>> {
        let (root, id) = db::place(dir);
        ensure!(root == self.root, "Conversation does not belong to this profile");
        if let Some(db) = self.database()?
            && let Some(authority) = load_authority(db, &id)?
        {
            return Ok(authority);
        }
        if let Some(authority) = read_legacy_authority(dir)? {
            return Ok(authority);
        }
        // Its owner may have moved it into the database in between.
        match self.database()? {
            Some(db) => Ok(load_authority(db, &id)?.flatten()),
            None => Ok(None),
        }
    }
}

pub fn has_conversation(dir: &Path) -> Result<bool> {
    let (root, id) = db::place(dir);
    if let Some(db) = db::open_existing(&root)? && stored(&db, &id)? {
        return Ok(true);
    }
    Ok(dir.join(LEGACY).is_file())
}

/// How many turns a saved conversation has, without reading them.
pub fn conversation_turns(dir: &Path) -> Result<usize> {
    let (root, id) = db::place(dir);
    if let Some(db) = db::open_existing(&root)? && stored(&db, &id)? {
        let count: i64 = db.query_row("SELECT count(*) FROM turns WHERE conversation = ?1", [&id], |row| row.get(0))?;
        return Ok(usize::try_from(count)?);
    }
    Ok(read_conversation(dir)?.0.turns.len())
}

/// Whether a catalog entry with no activity needs its conversation checked under the mutation lock.
pub fn conversation_may_have_turns(db: &rusqlite::Connection, dir: &Path) -> Result<bool> {
    let (_, id) = db::place(dir);
    let has_turns = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM turns WHERE conversation = ?1)",
        [&id],
        |row| row.get::<_, bool>(0),
    )?;
    Ok(has_turns || dir.join(LEGACY).try_exists()?)
}

/// Save a chat that does not exist yet.
pub fn create_conversation(dir: &Path, history: &History) -> Result<()> {
    let (root, id) = db::place(dir);
    let mut db = db::open(&root)?;
    let change = db::writing(&mut db)?;
    ensure!(!stored(&change, &id)?, "This conversation already exists");
    write_changes(&change, &id, None, &NativeRecord { history: history.clone(), authority: None, prompt_snapshots: BTreeMap::new() })?;
    change.commit().context("Could not save the conversation")
}

/// The chat in the JSON form that backups use.
pub fn conversation_json(dir: &Path) -> Result<Option<Value>> {
    read_record(dir)?.map(|record| serde_json::to_value(record).context("Could not write the conversation")).transpose()
}

/// Replace a chat nobody has open with its JSON form.
pub fn restore_conversation(dir: &Path, saved: Value) -> Result<()> {
    let record: NativeRecord = serde_json::from_value(saved).context("Could not read the saved conversation")?;
    ensure!(record.history.version == 1, "Unsupported conversation format {}", record.history.version);
    let (root, id) = db::place(dir);
    let mut db = db::open(&root)?;
    let change = db::writing(&mut db)?;
    change.execute("DELETE FROM conversations WHERE id = ?1", [&id])?;
    write_changes(&change, &id, None, &record)?;
    change.commit().context("Could not save the conversation")
}

/// Remove a chat from its profile's database. Its directory is the caller's.
pub fn delete_conversation(dir: &Path) -> Result<()> {
    let (root, id) = db::place(dir);
    if let Some(db) = db::open_existing(&root)? {
        if db.execute("DELETE FROM conversations WHERE id = ?1", [&id])? > 0 {
            db::settle(&db)?;
        }
    }
    Ok(())
}

fn read_record(dir: &Path) -> Result<Option<NativeRecord>> {
    let (root, id) = db::place(dir);
    let load = || -> Result<Option<NativeRecord>> {
        match db::open_existing(&root)? {
            Some(mut db) => load_record(&mut db, &id),
            None => Ok(None),
        }
    };
    if let Some(record) = load()? {
        return Ok(Some(record));
    }
    match read_legacy(dir)? {
        Some(record) => Ok(Some(record)),
        // Its owner may have moved it into the database in between.
        None => load(),
    }
}

fn stored(db: &rusqlite::Connection, id: &str) -> Result<bool> {
    Ok(db.query_row("SELECT EXISTS (SELECT 1 FROM conversations WHERE id = ?1)", [id], |row| row.get(0))?)
}

fn load_record(db: &mut rusqlite::Connection, id: &str) -> Result<Option<NativeRecord>> {
    // One transaction, so that the parts belong to the same save.
    let read = db.transaction()?;
    let Some((version, summary, authority)) = read
        .query_row("SELECT format, summary, authority FROM conversations WHERE id = ?1", [id], |row| {
            Ok((row.get::<_, u32>(0)?, row.get::<_, Option<String>>(1)?, row.get::<_, Option<String>>(2)?))
        })
        .optional()?
    else {
        return Ok(None);
    };
    let bodies = |table: &str| -> Result<Vec<String>> {
        Ok(read.prepare(&format!("SELECT body FROM {table} WHERE conversation = ?1 ORDER BY position"))?
            .query_map([id], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?)
    };
    const DAMAGED: &str = "Could not read the saved conversation";
    let turns = bodies("turns")?.iter().map(|body| serde_json::from_str(body)).collect::<serde_json::Result<_>>().context(DAMAGED)?;
    let summary = summary.map(|text| serde_json::from_str(&text)).transpose().context(DAMAGED)?;
    let has_snapshots: bool = read.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'conversation_prompt_snapshots')",
        [], |row| row.get(0),
    )?;
    let mut prompt_snapshots = BTreeMap::new();
    if has_snapshots {
        let mut query = read.prepare("SELECT scope, body FROM conversation_prompt_snapshots WHERE conversation = ?1")?;
        let rows = query.query_map([id], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?;
        for row in rows {
            let (scope, body) = row?;
            prompt_snapshots.insert(scope, serde_json::from_str(&body).context(DAMAGED)?);
        }
    }
    let authority = load_authority_in(&read, id, authority)?;
    Ok(Some(NativeRecord { history: History { version, turns, summary }, authority, prompt_snapshots }))
}

fn load_authority_in(read: &rusqlite::Connection, id: &str, authority: Option<String>) -> Result<Option<Value>> {
    const DAMAGED: &str = "Could not read the saved conversation";
    let mut authority: Option<Value> = authority.map(|text| serde_json::from_str(&text)).transpose().context(DAMAGED)?;
    if let Some(Value::Object(authority)) = &mut authority
        && authority.get("receipts").is_some_and(Value::is_null)
    {
        let bodies = read
            .prepare("SELECT body FROM receipts WHERE conversation = ?1 ORDER BY position")?
            .query_map([id], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        let receipts = bodies
            .iter()
            .map(|body| serde_json::from_str(body))
            .collect::<serde_json::Result<Vec<Value>>>()
            .context(DAMAGED)?;
        authority.insert("receipts".into(), Value::Array(receipts));
    }
    Ok(authority)
}

/// The conversation's authority from the database, or `None` when it has no row there.
fn load_authority(db: &mut rusqlite::Connection, id: &str) -> Result<Option<Option<Value>>> {
    // One transaction, so that the state and its receipts belong to the same save.
    let read = db.transaction()?;
    let Some(authority) = read
        .query_row("SELECT authority FROM conversations WHERE id = ?1", [id], |row| {
            row.get::<_, Option<String>>(0)
        })
        .optional()?
    else {
        return Ok(None);
    };
    Ok(Some(load_authority_in(&read, id, authority)?))
}

fn read_legacy_authority(dir: &Path) -> Result<Option<Option<Value>>> {
    #[derive(Deserialize)]
    struct Saved {
        #[serde(default)]
        authority: Option<Value>,
    }
    let file = match File::open(dir.join(LEGACY)) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("Could not open the saved conversation"),
    };
    let saved: Saved = serde_json::from_reader(std::io::BufReader::new(file))
        .context("Could not read the saved conversation")?;
    Ok(Some(saved.authority))
}

/// The authority without its receipts, which are stored one by one.
fn split(authority: Option<&Value>) -> (Option<Value>, &[Value]) {
    let Some(Value::Array(receipts)) = authority.and_then(|authority| authority.get("receipts")) else {
        return (authority.cloned(), &[]);
    };
    let head = authority.and_then(Value::as_object).expect("has receipts").iter()
        .map(|(key, value)| (key.clone(), if key == "receipts" { Value::Null } else { value.clone() })).collect();
    (Some(Value::Object(head)), receipts)
}

/// Write what differs from `before`, what the database holds now.
fn write_changes(change: &rusqlite::Transaction<'_>, id: &str, before: Option<&NativeRecord>, after: &NativeRecord) -> Result<()> {
    let (head, receipts) = split(after.authority.as_ref());
    let (old_head, old_receipts) = split(before.and_then(|record| record.authority.as_ref()));
    if before.is_none_or(|before| before.history.version != after.history.version || before.history.summary != after.history.summary || old_head != head) {
        change.execute(
            "INSERT INTO conversations (id, format, summary, authority) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (id) DO UPDATE SET format = excluded.format, summary = excluded.summary, authority = excluded.authority",
            rusqlite::params![
                id, after.history.version,
                after.history.summary.as_ref().map(serde_json::to_string).transpose()?,
                head.as_ref().map(serde_json::to_string).transpose()?,
            ],
        )?;
    }
    let old_turns = before.map_or(&[][..], |record| &record.history.turns);
    write_rows(change, "turns", id, old_turns, &after.history.turns)?;
    write_rows(change, "receipts", id, old_receipts, receipts)?;
    let old_snapshots = before.map(|record| &record.prompt_snapshots);
    if old_snapshots != Some(&after.prompt_snapshots) {
        if !after.prompt_snapshots.is_empty() {
            change.execute_batch("CREATE TABLE IF NOT EXISTS conversation_prompt_snapshots (
                conversation TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
                scope TEXT NOT NULL,
                body TEXT NOT NULL,
                PRIMARY KEY (conversation, scope)
            )")?;
        }
        if let Some(old) = old_snapshots {
            for scope in old.keys().filter(|scope| !after.prompt_snapshots.contains_key(*scope)) {
                change.execute("DELETE FROM conversation_prompt_snapshots WHERE conversation = ?1 AND scope = ?2", rusqlite::params![id, scope])?;
            }
        }
        for (scope, snapshot) in &after.prompt_snapshots {
            if old_snapshots.and_then(|old| old.get(scope)) != Some(snapshot) {
                change.execute("INSERT INTO conversation_prompt_snapshots (conversation, scope, body) VALUES (?1, ?2, ?3)
                    ON CONFLICT (conversation, scope) DO UPDATE SET body = excluded.body",
                    rusqlite::params![id, scope, serde_json::to_string(snapshot)?])?;
            }
        }
    }
    Ok(())
}

fn write_rows<T: Serialize + PartialEq>(change: &rusqlite::Transaction<'_>, table: &str, id: &str, before: &[T], after: &[T]) -> Result<()> {
    let mut save = change.prepare_cached(&format!(
        "INSERT INTO {table} (conversation, position, body) VALUES (?1, ?2, ?3)
         ON CONFLICT (conversation, position) DO UPDATE SET body = excluded.body"
    ))?;
    for (position, row) in after.iter().enumerate().filter(|(position, row)| before.get(*position) != Some(*row)) {
        save.execute(rusqlite::params![id, i64::try_from(position)?, serde_json::to_string(row)?])?;
    }
    if after.len() < before.len() {
        change.execute(&format!("DELETE FROM {table} WHERE conversation = ?1 AND position >= ?2"),
            rusqlite::params![id, i64::try_from(after.len())?])?;
    }
    Ok(())
}

fn read_legacy(dir: &Path) -> Result<Option<NativeRecord>> {
    #[derive(Deserialize)]
    struct Saved {
        #[serde(flatten)]
        record: NativeRecord,
        #[serde(default)]
        revision: u64,
    }
    let Saved { mut record, revision } = match File::open(dir.join(LEGACY)) {
        Ok(file) => serde_json::from_reader(std::io::BufReader::new(file)).context("Could not read the saved conversation")?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).context("Could not open the saved conversation"),
    };
    // A checkpoint was written whole or not at all; one that cannot be read loses only its turn's progress.
    if let Ok(bytes) = fs::read(dir.join(LEGACY_CHECKPOINT))
        && let Ok(saved) = serde_json::from_slice::<Checkpoint>(&bytes)
        && saved.revision == revision
        && saved.index + 1 == record.history.turns.len()
    {
        record.history.turns[saved.index] = saved.turn;
    }
    Ok(Some(record))
}

/// The transcript and, in the gateway, its state: saved together.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct NativeRecord {
    #[serde(flatten)]
    history: History,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    authority: Option<Value>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    prompt_snapshots: BTreeMap<String, PromptSnapshot>,
}

/// Caller holds the conversation lock. Retire files only after verifying the moved copy.
fn migrate_legacy(db: &mut rusqlite::Connection, id: &str, dir: &Path) -> Result<Option<NativeRecord>> {
    let record = load_record(db, id)?;
    if record.is_some() { return Ok(record); }
    let Some(legacy) = read_legacy(dir)? else { return Ok(None) };
    ensure!(legacy.history.version == 1, "Unsupported conversation format {}", legacy.history.version);
    let change = db::writing(db)?;
    write_changes(&change, id, None, &legacy)?;
    change.commit().context("Could not move the conversation into the chat database")?;
    let moved = load_record(db, id)?;
    ensure!(moved.as_ref() == Some(&legacy), "The conversation did not move into the chat database intact; its file was kept");
    db::retire(&dir.join(LEGACY));
    db::retire(&dir.join(LEGACY_CHECKPOINT));
    Ok(moved)
}

/// Gateway participants coordinate through one handle so a streaming save cannot replace a newly
/// admitted prompt.
pub struct Store {
    id: String,
    dir: PathBuf,
    saved: std::sync::Mutex<Saved>,
    _lock: File,
}

struct Saved {
    db: rusqlite::Connection,
    /// What the database holds; `None` before the first save. Only this handle writes the chat.
    record: Option<NativeRecord>,
}

impl Store {
    pub fn default_dir() -> Result<PathBuf> {
        let (root, pending) = crate::native_root::resolve()?;
        anyhow::ensure!(pending.is_none(), "Start Mercury or its gateway to finish migrating native profiles");
        Ok(root)
    }

    pub(crate) fn application_dir() -> Result<PathBuf> {
        crate::native_root::application_dir()
    }

    pub(crate) fn legacy_application_dir() -> Result<PathBuf> {
        crate::native_root::legacy_dir()
    }

    pub fn open(dir: &Path) -> Result<(Self, History)> {
        fs::create_dir_all(dir).context("Could not create the conversation directory")?;
        let lock = OpenOptions::new().create(true).truncate(false).read(true).write(true)
            .open(dir.join("session.lock")).context("Could not open the conversation lock")?;
        crate::file_lock::exclusive(&lock).context("This conversation is already open in another window or cannot be locked")?;
        let (root, id) = db::place(dir);
        let mut db = db::open(&root)?;
        let record = migrate_legacy(&mut db, &id, dir)?;
        let mut history = record.as_ref().map(|record| record.history.clone()).unwrap_or_default();
        if history.version != 1 { bail!("Unsupported conversation format {}", history.version); }
        let mut recovered = false;
        // Only the gateway can resolve the disposition of a claimed admission.
        if record.as_ref().is_none_or(|record| record.authority.is_none()) {
            for turn in &mut history.turns {
                if turn.status == Status::Running {
                    turn.status = Status::Interrupted;
                    recovered = true;
                }
            }
        }
        let store = Self { id, dir: dir.to_owned(), saved: Saved { db, record }.into(), _lock: lock };
        if recovered { store.save(&history)?; }
        Ok((store, history))
    }

    /// Find session loop timing hints without reading transcript or receipt rows.
    /// The gateway validates each hint against the session's current authority.
    pub fn session_loop_deadlines(profile: &Path) -> Result<Vec<(String, Option<i64>)>> {
        let Some(db) = db::open_existing(profile)? else { return Ok(Vec::new()); };
        let mut query = db.prepare(
            "WITH heads AS (
                 SELECT id, CASE WHEN json_valid(authority) THEN authority END AS head
                 FROM conversations WHERE id LIKE 'sessions/%'
             ), loop_fields AS (
                 SELECT id,
                     json_extract(head, '$.session_loop.next_due_ms') AS deadline,
                     json_type(head, '$.session_loop.next_due_ms') AS deadline_type,
                     json_type(head, '$.session_loop.active') = 'object' AS pending
                 FROM heads
             ), schedules AS (
                 SELECT id, pending,
                     CASE WHEN deadline_type = 'integer' AND typeof(deadline) = 'integer'
                         THEN deadline END AS due_ms
                 FROM loop_fields
             )
             SELECT substr(id, 10), due_ms FROM schedules WHERE due_ms IS NOT NULL OR pending",
        )?;
        let rows = query.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn authority(&self) -> Option<Value> {
        self.saved.lock().expect("conversation writer poisoned").record.as_ref()?.authority.clone()
    }

    pub(crate) fn prompt_snapshot(&self, key: &str) -> Option<PromptSnapshot> {
        self.saved.lock().expect("conversation writer poisoned").record.as_ref()?.prompt_snapshots.get(key).cloned()
    }

    pub(crate) fn pin_prompt_snapshot(&self, key: &str, snapshot: PromptSnapshot) -> Result<PromptSnapshot> {
        let mut saved = self.saved.lock().expect("conversation writer poisoned");
        if let Some(existing) = saved.record.as_ref().and_then(|record| record.prompt_snapshots.get(key)) {
            return Ok(existing.clone());
        }
        let Saved { db, record } = &mut *saved;
        let mut next = record.clone().unwrap_or_default();
        next.prompt_snapshots.insert(key.to_owned(), snapshot.clone());
        let change = db::writing(db)?;
        write_changes(&change, &self.id, record.as_ref(), &next)?;
        change.commit().context("Could not save the conversation")?;
        *record = Some(next);
        Ok(snapshot)
    }

    pub fn clear_prompt_snapshots(&self) -> Result<bool> {
        let mut saved = self.saved.lock().expect("conversation writer poisoned");
        let Saved { db, record } = &mut *saved;
        let Some(current) = record.as_ref() else { return Ok(false) };
        if current.prompt_snapshots.is_empty() { return Ok(false); }
        let mut next = current.clone();
        next.prompt_snapshots.clear();
        let change = db::writing(db)?;
        write_changes(&change, &self.id, record.as_ref(), &next)?;
        change.commit().context("Could not save the conversation")?;
        *record = Some(next);
        Ok(true)
    }

    pub fn commit(&self, history: Option<&History>, authority: &Value) -> Result<()> {
        self.replace(history, Some(authority), false, None::<fn() -> Result<()>>)
    }

    /// Commit only if the caller's fence still holds inside the write transaction.
    pub fn commit_checked(&self, history: Option<&History>, authority: &Value, before_commit: impl FnOnce() -> Result<()>) -> Result<()> {
        self.replace(history, Some(authority), false, Some(before_commit))
    }

    pub fn save(&self, history: &History) -> Result<()> {
        self.replace(Some(history), None, false, None::<fn() -> Result<()>>)
    }

    /// Commit a conversation update and invalidate every pinned prompt in the same transaction.
    pub fn commit_refreshing_prompt(&self, history: Option<&History>, authority: &Value) -> Result<()> {
        self.replace(history, Some(authority), true, None::<fn() -> Result<()>>)
    }

    fn replace(
        &self, history: Option<&History>, authority: Option<&Value>, refresh_prompt: bool,
        before_commit: Option<impl FnOnce() -> Result<()>>,
    ) -> Result<()> {
        let mut saved = time(StageName::DatabaseWait, || self.saved.lock().expect("conversation writer poisoned"));
        let _persist = stage(StageName::Persistence);
        let Saved { db, record } = &mut *saved;
        let next = NativeRecord {
            history: history.or(record.as_ref().map(|record| &record.history)).cloned().unwrap_or_default(),
            authority: authority.or(record.as_ref().and_then(|record| record.authority.as_ref())).cloned(),
            prompt_snapshots: if refresh_prompt { BTreeMap::new() } else { record.as_ref().map(|record| record.prompt_snapshots.clone()).unwrap_or_default() },
        };
        if record.as_ref() == Some(&next) && before_commit.is_none() {
            return Ok(());
        }
        let rewound = record.as_ref().is_some_and(|record| next.history.turns.len() < record.history.turns.len());
        if rewound {
            // The file the chat moved from still holds the turns being removed. It goes first: the
            // database has its contents, and if removing it fails nothing is committed, so a
            // retry of the same rewind tries both again instead of finding nothing to do.
            for kept in [LEGACY, LEGACY_CHECKPOINT] {
                match fs::remove_file(self.dir.join(format!("{kept}.{}", db::MIGRATED))) {
                    Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                        return Err(error).context("Could not remove the chat's earlier file");
                    }
                    _ => {}
                }
            }
        }
        let change = db::writing(db)?;
        write_changes(&change, &self.id, record.as_ref(), &next)?;
        if let Some(check) = before_commit { check()?; }
        change.commit().context("Could not save the conversation")?;
        *record = Some(next);
        Ok(())
    }
}

#[cfg(test)]
mod storage_tests {
    use super::*;
    use serde_json::json;

    fn running(text: &str) -> Turn {
        Turn { message_times: vec![], attachments: vec![], prompt: "p".into(), context: String::new(), model: "m".into(),
            entries: vec![Entry::Assistant { continuation: None, text: text.into(), calls: vec![] }], status: Status::Running }
    }

    /// A chat as an earlier version saved it.
    fn legacy(dir: &Path, history: &History, authority: Option<Value>, revision: u64) {
        let mut saved = serde_json::to_value(history).unwrap();
        if let Some(authority) = authority { saved["authority"] = authority; }
        saved["revision"] = json!(revision);
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join(LEGACY), serde_json::to_vec(&saved).unwrap()).unwrap();
    }

    #[test]
    fn the_turn_probe_finds_database_and_legacy_conversations_but_skips_empty_ones() {
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        let empty = sessions.join("empty");
        let native = sessions.join("native");
        let old = sessions.join("legacy");
        let history = History { turns: vec![running("A saved reply")], ..Default::default() };
        create_conversation(&empty, &History::default()).unwrap();
        create_conversation(&native, &history).unwrap();
        legacy(&old, &history, None, 1);

        let db = db::open(root.path()).unwrap();
        assert!(!conversation_may_have_turns(&db, &empty).unwrap());
        assert!(conversation_may_have_turns(&db, &native).unwrap());
        assert!(conversation_may_have_turns(&db, &old).unwrap());
    }

    fn rows_written(store: &Store, save: impl FnOnce()) -> u64 {
        // Count only canonical rows: derived FTS tables and their shadow writes are
        // intentionally excluded from the incremental transcript-write invariant.
        {
            let saved = store.saved.lock().unwrap();
            saved.db.execute_batch("CREATE TEMP TABLE write_audit (event INTEGER);").unwrap();
            for table in ["conversations", "turns", "receipts"] {
                for action in ["INSERT", "UPDATE", "DELETE"] {
                    saved.db.execute_batch(&format!(
                        "CREATE TEMP TRIGGER audit_{table}_{action} AFTER {action} ON main.{table} BEGIN INSERT INTO write_audit VALUES (1); END;"
                    )).unwrap();
                }
            }
        }
        save();
        let saved = store.saved.lock().unwrap();
        let count: i64 = saved.db.query_row("SELECT count(*) FROM write_audit", [], |row| row.get(0)).unwrap();
        for table in ["conversations", "turns", "receipts"] {
            for action in ["INSERT", "UPDATE", "DELETE"] {
                saved.db.execute_batch(&format!("DROP TRIGGER audit_{table}_{action};")).unwrap();
            }
        }
        saved.db.execute_batch("DROP TABLE write_audit;").unwrap();
        u64::try_from(count).unwrap()
    }

    #[test]
    fn saves_write_only_the_rows_that_changed_and_survive_a_crash() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("sessions/chat");
        let (store, mut history) = Store::open(&dir).unwrap();
        for n in 0..50 {
            history.turns.push(Turn { status: Status::Complete, ..running(&format!("old {n}")) });
        }
        history.turns.push(running(""));
        store.save(&history).unwrap();
        history.turns[50] = running("partial reply");
        assert_eq!(rows_written(&store, || store.save(&history).unwrap()), 1);
        assert_eq!(rows_written(&store, || store.save(&history).unwrap()), 0);
        assert_eq!(read_history(&dir).unwrap(), history);
        drop(store);

        // Reopening after a crash keeps what had streamed.
        let (store, mut reopened) = Store::open(&dir).unwrap();
        assert_eq!(reopened.turns[50].status, Status::Interrupted);
        assert!(matches!(&reopened.turns[50].entries[0], Entry::Assistant { text, .. } if text == "partial reply"));
        reopened.turns.truncate(2);
        store.save(&reopened).unwrap();
        assert_eq!(read_history(&dir).unwrap(), reopened);
        assert!(!dir.join(LEGACY).exists());
    }

    #[test]
    fn restricting_history_to_text_keeps_the_remaining_message_times() {
        let mut history: History = serde_json::from_value(json!({
            "version": 1,
            "turns": [{
                "prompt": "Question", "model": "test", "status": {"state":"complete"},
                "message_times": [1, 2, 3, 4, 5],
                "entries": [
                    {"role":"assistant", "text":"Checking", "calls":[{"id":"call", "name":"clock", "arguments":"{}"}]},
                    {"role":"tool", "id":"call", "name":"clock", "approved":false, "result":"Result"},
                    {"role":"user", "text":"Continue"},
                    {"role":"assistant", "text":"Answer", "calls":[]}
                ]
            }, {
                "prompt": "Older saved turn", "model": "test", "status": {"state":"complete"},
                "entries": [{"role":"assistant", "text":"Older answer", "calls":[]}]
            }]
        })).unwrap();
        history.restrict_to_text();
        assert_eq!(history.turns[0].message_times, vec![Some(1), Some(2), Some(4), Some(5)]);
        assert_eq!(history.turns[0].entries.len(), 3);
        assert!(history.turns[1].message_times.is_empty());
        assert!(matches!(&history.turns[0].entries[0], Entry::Assistant { calls, .. } if calls.is_empty()));
        let temporary = tempfile::tempdir().unwrap();
        create_conversation(temporary.path(), &history).unwrap();
        assert_eq!(read_history(temporary.path()).unwrap(), history);
        history.rewind(1);
        assert_eq!(history.turns[0].message_times, vec![Some(1), Some(2), Some(4), Some(5)]);
    }

    #[test]
    fn rewind_clears_provider_continuation_and_keeps_only_a_valid_summary() {
        let mut retained = running("retained");
        retained.entries.push(Entry::Assistant {
            text: "reply".into(),
            calls: Vec::new(),
            continuation: Some(ProviderContinuation {
                route: "test".into(),
                reasoning_content: "provider state".into(),
                parts: Vec::new(),
                call_extra_content: BTreeMap::new(),
            }),
        });
        let mut history = History {
            turns: vec![retained, running("removed")],
            summary: Some(Summary { through: 1, text: "prefix".into(), compressions: 1 }),
            ..History::default()
        };

        history.rewind(1);
        assert_eq!(history.active_summary().unwrap().text, "prefix");
        assert!(matches!(history.turns[0].entries.last(), Some(Entry::Assistant { continuation: None, .. })));
        history.rewind(0);
        assert!(history.summary.is_none());
    }

    #[test]
    fn loop_discovery_includes_pending_and_armed_sessions_only() {
        let root = tempfile::tempdir().unwrap();
        assert!(Store::session_loop_deadlines(root.path()).unwrap().is_empty());

        for (path, state) in [
            ("sessions/armed", json!({"next_due_ms": 1000})),
            ("sessions/pending", json!({"active": {"loop_id": "loop", "ordinal": 1}, "next_due_ms": "bad"})),
            ("sessions/invalid-deadline", json!({"next_due_ms": u64::MAX})),
            ("sessions/paused", json!({"active": null, "next_due_ms": null})),
            ("sessions/legacy", Value::Null),
            ("subagents/hidden", json!({"next_due_ms": 1000})),
        ] {
            let (store, _) = Store::open(&root.path().join(path)).unwrap();
            store.commit(None, &json!({"session_loop": state, "receipts": []})).unwrap();
        }

        db::open(root.path()).unwrap().execute(
            "INSERT INTO conversations (id, format, authority) VALUES ('sessions/damaged', 1, '{')",
            [],
        ).unwrap();

        let mut schedules = Store::session_loop_deadlines(root.path()).unwrap();
        schedules.sort();
        assert_eq!(schedules, vec![("armed".into(), Some(1000)), ("pending".into(), None)]);
    }

    #[test]
    fn a_pinned_plugin_prompt_follows_the_system_prompt_only_when_there_is_one() {
        let mut snapshot = PromptSnapshot { system: "pinned".into(), host_system: None, plugin_prompt: String::new(), plugin_references: vec![], tools: vec![], owners: BTreeMap::new() };
        assert_eq!(snapshot.with_plugin_prompt("base"), "base");
        snapshot.plugin_prompt = "plugins".into();
        assert_eq!(snapshot.with_plugin_prompt("base"), "base\n\nplugins");
    }

    #[test]
    fn prompt_snapshots_survive_reopen_backup_and_clear_without_changing_history_or_receipts() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("sessions/chat");
        let copy = root.path().join("sessions/copy");
        let mut history = History { summary: Some(Summary { through: 1, text: "older".into(), compressions: 1 }), ..Default::default() };
        history.turns.push(running("partial"));
        let authority = json!({"version":1,"receipts":[{"id":"one"},{"id":"two"}]});
        legacy(&dir, &history, Some(authority.clone()), 1);
        let (store, opened) = Store::open(&dir).unwrap();
        assert_eq!(opened, history);
        assert!(store.prompt_snapshot("native").is_none());
        assert!(!store.saved.lock().unwrap().db.query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE name = 'conversation_prompt_snapshots')", [], |row| row.get::<_, bool>(0),
        ).unwrap());
        let snapshot = PromptSnapshot { system: "pinned".into(), host_system: None, plugin_prompt: String::new(), plugin_references: vec![], tools: vec![json!({"name":"a"})], owners: BTreeMap::from([("a".into(), "owner".into())]) };
        assert_eq!(store.pin_prompt_snapshot("native", snapshot.clone()).unwrap(), snapshot);
        let other = PromptSnapshot { system: "other".into(), host_system: None, plugin_prompt: String::new(), plugin_references: vec![], tools: vec![], owners: BTreeMap::new() };
        assert_eq!(store.pin_prompt_snapshot("native", other.clone()).unwrap(), snapshot);
        store.pin_prompt_snapshot("child", other.clone()).unwrap();
        {
            let saved = store.saved.lock().unwrap();
            let raw: String = saved.db.query_row("SELECT summary FROM conversations WHERE id = ?1", [&store.id], |row| row.get(0)).unwrap();
            let old_reader: Summary = serde_json::from_str(&raw).unwrap();
            assert_eq!(Some(old_reader), history.summary);
            let count: i64 = saved.db.query_row("SELECT count(*) FROM conversation_prompt_snapshots WHERE conversation = ?1", [&store.id], |row| row.get(0)).unwrap();
            assert_eq!(count, 2);
        }
        history.turns[0] = running("more");
        store.save(&history).unwrap();
        store.commit(None, &authority).unwrap();
        assert!(!serde_json::to_value(&history).unwrap().as_object().unwrap().contains_key("prompt_snapshots"));
        restore_conversation(&copy, conversation_json(&dir).unwrap().unwrap()).unwrap();
        drop(store);
        let (store, reopened) = Store::open(&dir).unwrap();
        assert_eq!(reopened, history);
        assert_eq!(store.authority(), Some(authority.clone()));
        assert_eq!(store.prompt_snapshot("native"), Some(snapshot.clone()));
        assert_eq!(store.prompt_snapshot("child"), Some(other));
        let (backup, _) = Store::open(&copy).unwrap();
        assert_eq!(backup.prompt_snapshot("native"), Some(snapshot));
        assert!(store.clear_prompt_snapshots().unwrap());
        assert!(!store.clear_prompt_snapshots().unwrap());
        {
            let saved = store.saved.lock().unwrap();
            let count: i64 = saved.db.query_row("SELECT count(*) FROM conversation_prompt_snapshots WHERE conversation = ?1", [&store.id], |row| row.get(0)).unwrap();
            assert_eq!(count, 0);
        }
        assert_eq!(read_conversation(&dir).unwrap(), (history.clone(), Some(authority)));
        drop(store);
        let (store, reopened) = Store::open(&dir).unwrap();
        assert_eq!(reopened, history);
        assert!(store.prompt_snapshot("native").is_none());
    }

    #[test]
    fn refreshing_commit_atomically_preserves_history_and_receipts() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("sessions/chat");
        let (store, mut history) = Store::open(&dir).unwrap();
        history.turns.push(Turn { status: Status::Complete, ..running("answer") });
        let authority = json!({"version":1,"receipts":[{"id":"first"},{"id":"second"}]});
        store.commit(Some(&history), &authority).unwrap();
        let snapshot = PromptSnapshot { system: "pinned".into(), host_system: None, plugin_prompt: String::new(), plugin_references: vec![], tools: vec![], owners: BTreeMap::new() };
        store.pin_prompt_snapshot("native", snapshot.clone()).unwrap();
        store.pin_prompt_snapshot("child", snapshot).unwrap();
        history.summary = Some(Summary { through: 1, text: "compressed".into(), compressions: 1 });
        store.commit_refreshing_prompt(Some(&history), &authority).unwrap();
        drop(store);
        let (store, reopened) = Store::open(&dir).unwrap();
        assert_eq!(reopened, history);
        assert_eq!(store.authority(), Some(authority));
        assert!(store.prompt_snapshot("native").is_none());
        assert!(store.prompt_snapshot("child").is_none());
    }

    #[test]
    fn a_commit_saves_the_transcript_and_the_gateway_state_together() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("sessions/chat");
        let (store, mut history) = Store::open(&dir).unwrap();
        history.turns.push(running("a"));
        let mut authority = json!({"version":1,"generation":4,"receipts":[{"id":"one"},{"id":"two"}]});
        store.commit(Some(&history), &authority).unwrap();
        assert_eq!(read_conversation(&dir).unwrap(), (history.clone(), Some(authority.clone())));
        authority["receipts"][1]["status"] = json!("terminal");
        assert_eq!(rows_written(&store, || store.commit(None, &authority).unwrap()), 1);
        history.turns[0] = running("ab");
        store.save(&history).unwrap();
        for changed in [json!({"receipts":[{"id":"two"}]}), json!({"receipts":[]}), json!({"receipts":null}), json!({"other":1})] {
            store.commit(None, &changed).unwrap();
            let (saved, read) = read_conversation(&dir).unwrap();
            assert_eq!(saved, history);
            // A missing list and an empty one mean the same to the gateway.
            let expected = if changed["receipts"].is_null() && changed.get("receipts").is_some() { json!({"receipts":[]}) } else { changed };
            assert_eq!(read.unwrap(), expected);
        }
        drop(store);
        // The owner, not the engine, decides about a turn that was running.
        assert_eq!(Store::open(&dir).unwrap().1.turns[0].status, Status::Running);
    }

    #[test]
    fn rejected_checked_commit_rolls_back_history_and_authority() {
        use std::sync::atomic::{AtomicBool, Ordering};

        static BLOCKED: AtomicBool = AtomicBool::new(false);
        fn busy(_: i32) -> bool {
            BLOCKED.store(true, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(1));
            true
        }

        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("sessions/chat");
        let (store, mut history) = Store::open(&dir).unwrap();
        history.turns.push(running("before"));
        let initial = json!({"version":1,"generation":1});
        store.commit(Some(&history), &initial).unwrap();
        let original = history.clone();
        history.turns[0] = running("rejected");
        let rejected = json!({"version":1,"generation":2});
        let mut other = db::open(root.path()).unwrap();
        let held = db::writing(&mut other).unwrap();
        BLOCKED.store(false, Ordering::SeqCst);
        store.saved.lock().unwrap().db.busy_handler(Some(busy)).unwrap();
        let live = AtomicBool::new(true);
        let error = std::thread::scope(|scope| {
            let attempt = scope.spawn(|| store.commit_checked(Some(&history), &rejected, || {
                anyhow::ensure!(live.load(Ordering::SeqCst), "lease expired");
                Ok(())
            }));
            // SQLite's busy handler confirms the commit has reached the held write lock.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !BLOCKED.load(Ordering::SeqCst) {
                assert!(std::time::Instant::now() < deadline, "commit did not reach the held write lock");
                std::thread::yield_now();
            }
            live.store(false, Ordering::SeqCst);
            held.commit().unwrap();
            attempt.join().unwrap().unwrap_err()
        });
        assert!(error.to_string().contains("lease expired"));
        assert_eq!(store.authority(), Some(initial.clone()));
        assert_eq!(read_conversation(&dir).unwrap(), (original.clone(), Some(initial.clone())));
        // A subsequent authority-only commit must retain the old history in the writer's cache too.
        let after = json!({"version":1,"generation":3});
        store.commit(None, &after).unwrap();
        assert_eq!(read_conversation(&dir).unwrap(), (original, Some(after)));
    }

    #[test]
    fn a_json_chat_moves_once_with_its_running_turn_and_keeps_its_file() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("sessions/chat");
        let mut history = History { summary: Some(Summary { through: 1, text: "earlier".into(), compressions: 1 }), ..Default::default() };
        history.turns = vec![Turn { status: Status::Complete, ..running("done") }, running("")];
        let authority = json!({"version":1,"receipts":[{"id":"r","n":[1,2]}],"staged":{"x":1}});
        legacy(&dir, &history, Some(authority.clone()), 7);
        let checkpoint = Checkpoint { revision: 7, index: 1, turn: running("streamed") };
        fs::write(dir.join(LEGACY_CHECKPOINT), serde_json::to_vec(&checkpoint).unwrap()).unwrap();
        let original = fs::read(dir.join(LEGACY)).unwrap();
        history.turns[1] = running("streamed");

        // Reading does not move it.
        assert!(has_conversation(&dir).unwrap());
        assert_eq!(read_conversation(&dir).unwrap(), (history.clone(), Some(authority.clone())));
        assert!(!root.path().join(db::FILE).exists());

        let (store, opened) = Store::open(&dir).unwrap();
        assert_eq!(opened, history);
        assert_eq!(store.authority(), Some(authority.clone()));
        assert!(!dir.join(LEGACY).exists() && !dir.join(LEGACY_CHECKPOINT).exists());
        assert_eq!(fs::read(dir.join(format!("{LEGACY}.{}", db::MIGRATED))).unwrap(), original);
        drop(store);

        // A file that could not be renamed, or that an older version left, does not replace the chat.
        legacy(&dir, &History::default(), None, 1);
        assert_eq!(Store::open(&dir).unwrap().1, history);
        assert_eq!(read_conversation(&dir).unwrap().1, Some(authority));
    }

    #[test]
    fn rewinding_a_moved_chat_removes_its_earlier_file() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("sessions/chat");
        let mut history = History::default();
        history.turns = vec![Turn { status: Status::Complete, ..running("first") }, Turn { status: Status::Complete, ..running("secret second") }];
        legacy(&dir, &history, None, 1);
        fs::write(dir.join(LEGACY_CHECKPOINT), b"{}").unwrap();
        let kept = dir.join(format!("{LEGACY}.{}", db::MIGRATED));
        let checkpoint = dir.join(format!("{LEGACY_CHECKPOINT}.{}", db::MIGRATED));
        let (store, mut opened) = Store::open(&dir).unwrap();
        assert!(kept.exists() && checkpoint.exists(), "the file is kept after the move");
        opened.turns.push(Turn { status: Status::Complete, ..running("third") });
        store.save(&opened).unwrap();
        assert!(kept.exists(), "a new reply does not remove it");
        opened.rewind(1);
        store.save(&opened).unwrap();
        assert!(!kept.exists() && !checkpoint.exists(), "the removed turns are not kept in the earlier file");
        assert_eq!(read_history(&dir).unwrap(), opened);
        opened.rewind(0);
        store.save(&opened).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_rewind_whose_cleanup_failed_finishes_on_retry() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("sessions/chat");
        let mut history = History::default();
        history.turns = vec![Turn { status: Status::Complete, ..running("first") }, Turn { status: Status::Complete, ..running("secret second") }];
        legacy(&dir, &history, None, 1);
        let kept = dir.join(format!("{LEGACY}.{}", db::MIGRATED));
        let (store, mut opened) = Store::open(&dir).unwrap();
        opened.rewind(1);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
        let failed = store.save(&opened);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(failed.is_err());
        store.save(&opened).unwrap();
        assert!(!kept.exists(), "the retry removes the earlier file");
        assert_eq!(read_history(&dir).unwrap(), opened);
    }

    /// A process that dies while saving leaves the last whole save.
    #[test]
    fn a_killed_writer_leaves_whole_saves() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("sessions/chat");
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "history::storage_tests::child_saves_until_killed", "--nocapture"])
            .env("MERCURY_TEST_SAVES", &dir).stdout(std::process::Stdio::null()).spawn().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while read_history(&dir).map_or(0, |history| history.turns.len()) < 5 {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        child.kill().unwrap();
        child.wait().unwrap();
        let (history, authority) = read_conversation(&dir).unwrap();
        assert!(history.turns.len() >= 5);
        // Each save adds one turn and one receipt. Neither is ever without the other.
        assert_eq!(authority.unwrap()["receipts"].as_array().unwrap().len(), history.turns.len());
        assert_eq!(Store::open(&dir).unwrap().1, history);
    }

    #[test]
    fn child_saves_until_killed() {
        let Some(dir) = std::env::var_os("MERCURY_TEST_SAVES") else { return };
        let (store, mut history) = Store::open(Path::new(&dir)).unwrap();
        let mut receipts = Vec::new();
        loop {
            history.turns.push(Turn { status: Status::Complete, ..running(&"x".repeat(20_000)) });
            receipts.push(json!({"turn": history.turns.len(), "text": "y".repeat(20_000)}));
            store.commit(Some(&history), &json!({"receipts": receipts})).unwrap();
        }
    }

    #[test]
    fn a_long_chat_does_not_rewrite_itself_for_one_more_reply() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("sessions/chat");
        let (store, mut history) = Store::open(&dir).unwrap();
        let mut authority = json!({"generation": 0, "receipts": []});
        for n in 0..400 {
            history.turns.push(Turn { status: Status::Complete, ..running(&"z".repeat(2_000)) });
            authority["receipts"].as_array_mut().unwrap().push(json!({"n": n, "text": "r".repeat(2_000)}));
        }
        store.commit(Some(&history), &authority).unwrap();
        history.turns.push(running(""));
        authority["generation"] = json!(1);
        authority["receipts"].as_array_mut().unwrap().push(json!({"n": 400}));
        assert_eq!(rows_written(&store, || store.commit(Some(&history), &authority).unwrap()), 3, "the turn, its receipt and the state");
        assert_eq!(read_conversation(&dir).unwrap(), (history, Some(authority)));
    }

    #[test]
    fn a_damaged_json_chat_is_reported_and_left_alone() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("sessions/chat");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(LEGACY), b"{\"version\":1,\"turns\":[").unwrap();
        assert!(Store::open(&dir).is_err());
        assert_eq!(fs::read(dir.join(LEGACY)).unwrap(), b"{\"version\":1,\"turns\":[");
        legacy(&dir, &History { version: 2, ..Default::default() }, None, 1);
        assert!(Store::open(&dir).is_err());
        assert!(dir.join(LEGACY).is_file());
        // A checkpoint from another save is not applied.
        let mut history = History::default();
        history.turns.push(Turn { status: Status::Complete, ..running("saved") });
        legacy(&dir, &history, None, 2);
        let stale = Checkpoint { revision: 1, index: 0, turn: running("stale") };
        fs::write(dir.join(LEGACY_CHECKPOINT), serde_json::to_vec(&stale).unwrap()).unwrap();
        assert_eq!(Store::open(&dir).unwrap().1, history);
    }

    #[test]
    fn authority_reader_finds_database_created_after_first_lookup() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("sessions/new");
        let mut reader = AuthorityReader::open(root.path());
        assert_eq!(reader.read(&dir).unwrap(), None);
        let (store, history) = Store::open(&dir).unwrap();
        let authority = json!({"version":1, "receipts":[{"id":"later","status":"queued"}]});
        store.commit(Some(&history), &authority).unwrap();
        assert_eq!(reader.read(&dir).unwrap(), Some(authority));
    }

    #[test]
    fn authority_reader_skips_transcripts_and_snapshots_and_keeps_split_receipts() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("sessions/chat");
        let (store, mut history) = Store::open(&dir).unwrap();
        history.turns.push(running("long transcript"));
        let authority = json!({
            "version": 1,
            "generation": 3,
            "receipts": [{"id": "first", "status": "queued"}, {"id": "second", "status": "terminal"}]
        });
        store.commit(Some(&history), &authority).unwrap();
        let snapshot = PromptSnapshot {
            system: "pinned".into(),
            host_system: None,
            plugin_prompt: String::new(),
            plugin_references: vec![],
            tools: vec![json!({"name": "tool"})],
            owners: BTreeMap::new(),
        };
        store.pin_prompt_snapshot("native", snapshot).unwrap();
        drop(store);
        let (profile, id) = db::place(&dir);
        let db = db::open(&profile).unwrap();
        db.execute("UPDATE turns SET body = '{' WHERE conversation = ?1", [&id]).unwrap();
        db.execute(
            "UPDATE conversation_prompt_snapshots SET body = '{' WHERE conversation = ?1",
            [&id],
        )
        .unwrap();
        assert!(read_conversation(&dir).is_err());
        assert_eq!(saved_authority(&dir).unwrap(), Some(authority.clone()));
        let mut reader = AuthorityReader::open(&profile);
        assert_eq!(reader.read(&dir).unwrap(), Some(authority));
    }

    #[test]
    fn legacy_authority_propagates_open_errors_other_than_missing_files() {
        // An embedded NUL fails before filesystem access, even for privileged test users.
        let error = read_legacy_authority(Path::new("invalid\0chat")).unwrap_err();
        assert_eq!(error.downcast_ref::<std::io::Error>().unwrap().kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn authority_reader_falls_back_to_legacy_and_reports_damaged_chats_apart() {
        let root = tempfile::tempdir().unwrap();
        let authority = json!({"version": 1, "receipts": [{"id": "old", "status": "queued"}]});
        let legacy_dir = root.path().join("sessions/legacy");
        legacy(&legacy_dir, &History::default(), Some(authority.clone()), 1);
        let empty_dir = root.path().join("sessions/empty");
        create_conversation(&empty_dir, &History::default()).unwrap();
        // A row without authority does not fall back to a leftover legacy file.
        legacy(&empty_dir, &History::default(), Some(authority.clone()), 1);
        let plain_dir = root.path().join("sessions/plain");
        let (store, mut history) = Store::open(&plain_dir).unwrap();
        history.turns.push(running("x"));
        store.commit(Some(&history), &json!({"version": 1, "receipts": []})).unwrap();
        drop(store);
        let inline_dir = root.path().join("sessions/inline");
        let (store, history) = Store::open(&inline_dir).unwrap();
        store.commit(Some(&history), &json!({"version": 1, "generation": 2})).unwrap();
        drop(store);
        let damaged_dir = root.path().join("sessions/damaged");
        create_conversation(&damaged_dir, &History::default()).unwrap();
        let broken_dir = root.path().join("sessions/broken");
        fs::create_dir_all(&broken_dir).unwrap();
        fs::write(broken_dir.join(LEGACY), b"{").unwrap();
        let (profile, damaged_id) = db::place(&damaged_dir);
        db::open(&profile)
            .unwrap()
            .execute(
                "UPDATE conversations SET authority = '{' WHERE id = ?1",
                [&damaged_id],
            )
            .unwrap();

        let mut reader = AuthorityReader::open(&profile);
        assert_eq!(reader.read(&legacy_dir).unwrap(), Some(authority.clone()));
        assert_eq!(reader.read(&empty_dir).unwrap(), None);
        assert_eq!(
            reader.read(&plain_dir).unwrap(),
            Some(json!({"version": 1, "receipts": []}))
        );
        assert_eq!(
            reader.read(&inline_dir).unwrap(),
            Some(json!({"version": 1, "generation": 2}))
        );
        assert!(reader.read(&damaged_dir).is_err());
        assert!(reader.read(&broken_dir).is_err());
        assert!(
            saved_authority(&damaged_dir)
                .unwrap_err()
                .to_string()
                .contains("Could not read the saved conversation")
        );
        let other = tempfile::tempdir().unwrap();
        let other_dir = other.path().join("sessions/other");
        create_conversation(&other_dir, &History::default()).unwrap();
        assert!(reader.read(&other_dir).is_err(), "another profile is refused");

        let legacy_only = tempfile::tempdir().unwrap();
        let old = legacy_only.path().join("sessions/old");
        legacy(&old, &History::default(), Some(authority.clone()), 1);
        assert_eq!(saved_authority(&old).unwrap(), Some(authority.clone()));
        assert_eq!(
            saved_authority(&legacy_only.path().join("sessions/missing")).unwrap(),
            None
        );
        let mut legacy_reader = AuthorityReader::open(legacy_only.path());
        assert_eq!(legacy_reader.read(&old).unwrap(), Some(authority));
        assert_eq!(
            legacy_reader
                .read(&legacy_only.path().join("sessions/missing"))
                .unwrap(),
            None
        );
    }

    #[test]
    fn chats_share_a_database_and_are_created_backed_up_and_deleted_apart() {
        let root = tempfile::tempdir().unwrap();
        let (a, b) = (root.path().join("sessions/a"), root.path().join("sessions/b"));
        let mut history = History::default();
        history.turns.push(Turn { status: Status::Complete, ..running("kept") });
        create_conversation(&a, &history).unwrap();
        assert!(create_conversation(&a, &history).is_err());
        let (open_a, _) = Store::open(&a).unwrap();
        assert!(Store::open(&a).is_err(), "one owner at a time");
        restore_conversation(&b, conversation_json(&a).unwrap().unwrap()).unwrap();
        let (open_b, mut other) = Store::open(&b).unwrap();
        other.turns.push(Turn { status: Status::Complete, ..running("only b") });
        open_b.save(&other).unwrap();
        assert_eq!(read_history(&a).unwrap(), history);
        assert_eq!(read_history(&b).unwrap(), other);
        drop((open_a, open_b));
        delete_conversation(&a).unwrap();
        assert!(!has_conversation(&a).unwrap() && conversation_json(&a).unwrap().is_none());
        assert_eq!(read_history(&b).unwrap(), other);
        assert!(restore_conversation(&a, json!({"version":3,"turns":[]})).is_err());
    }

    #[test]
    fn deleting_a_chat_does_not_wait_on_a_reader_that_holds_the_log() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("sessions/a");
        let mut history = History::default();
        history.turns.push(Turn { status: Status::Complete, ..running("kept") });
        create_conversation(&dir, &history).unwrap();
        let (profile, _) = db::place(&dir);
        let reader = db::open(&profile).unwrap();
        reader.execute_batch("BEGIN").unwrap();
        let _: i64 = reader.query_row("SELECT count(*) FROM conversations", [], |row| row.get(0)).unwrap();
        let started = std::time::Instant::now();
        delete_conversation(&dir).unwrap();
        let elapsed = started.elapsed();
        assert!(!has_conversation(&dir).unwrap(), "the delete still lands");
        reader.execute_batch("COMMIT").unwrap();
        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "a held log must not stall the delete: {elapsed:?}"
        );
        // Keep the connection open so SQLite cannot truncate on last close.
        let log = profile.join("mercury.db-wal");
        assert!(fs::metadata(&log).unwrap().len() > 0);
        db::settle(&reader).unwrap();
        let timeout: i64 = reader.query_row("PRAGMA busy_timeout", [], |row| row.get(0)).unwrap();
        assert_eq!(timeout, 15_000, "ordinary writes still wait for other writers");
        assert_eq!(fs::metadata(&log).map(|meta| meta.len()).unwrap_or(0), 0, "a free log is truncated");
    }
}

/// Atomically replace the destination with an already prepared temporary file.
#[cfg(not(windows))]
/// Atomically replace a file, retrying transient sharing errors on Windows.
pub fn persist_with_retry(file: NamedTempFile, path: &Path) -> Result<File, tempfile::PersistError> {
    file.persist(path)
}

/// Atomically replace the destination, retrying transient Windows sharing failures.
#[cfg(windows)]
/// Atomically replace a file, retrying transient sharing errors on Windows.
pub fn persist_with_retry(mut file: NamedTempFile, path: &Path) -> Result<File, tempfile::PersistError> {
    // Windows may briefly deny replacing a file held by a reader. Retry the same
    // synced file, keeping the previous version intact on every failure.
    for delay_ms in [5, 10, 20, 40, 80, 160] {
        match file.persist(path) {
            Err(error) if matches!(error.error.raw_os_error(), Some(5 | 32 | 33)) => {
                file = error.file;
                std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            }
            result => return result,
        }
    }
    file.persist(path)
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::{io::Write, os::windows::fs::OpenOptionsExt};

    #[test]
    fn atomic_conversation_replace_retries_a_reader_and_preserves_the_previous_record_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("conversation.json");
        fs::write(&path, b"old").unwrap();
        let hold_reader = || OpenOptions::new().read(true).share_mode(1).open(&path).unwrap();
        let pending = |data: &[u8]| {
            let mut file = NamedTempFile::new_in(dir.path()).unwrap();
            file.write_all(data).unwrap();
            file.as_file().sync_all().unwrap();
            file
        };
        let reader = hold_reader();
        let denied = pending(b"new").persist(&path).unwrap_err();
        assert!(matches!(denied.error.raw_os_error(), Some(5 | 32 | 33)));
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(30));
            drop(reader);
        });
        persist_with_retry(denied.file, &path).unwrap();
        release.join().unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");

        let reader = hold_reader();
        let denied = persist_with_retry(pending(b"next"), &path).unwrap_err();
        assert!(matches!(denied.error.raw_os_error(), Some(5 | 32 | 33)));
        drop(reader);
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(fs::read(denied.file.path()).unwrap(), b"next");
    }
}

/// Migrate eligible legacy transcripts through the existing locked open path. Unreadable
/// or busy legacy files do not hide matches in other conversations.
pub(crate) fn migrate_search_legacy(root: &Path, ids: &[String]) -> Result<()> {
    let sessions = root.join("sessions");
    if !fs::symlink_metadata(&sessions).is_ok_and(|m| m.file_type().is_dir()) { return Ok(()); }
    for id in ids {
        let dir = sessions.join(id);
        if !fs::symlink_metadata(&dir).is_ok_and(|m| m.file_type().is_dir()) { continue; }
        let regular_or_absent = |name: &str| match fs::symlink_metadata(dir.join(name)) {
            Ok(metadata) => metadata.file_type().is_file(),
            Err(error) => error.kind() == std::io::ErrorKind::NotFound,
        };
        if !fs::symlink_metadata(dir.join(LEGACY)).is_ok_and(|m| m.file_type().is_file())
            || !regular_or_absent(LEGACY_CHECKPOINT) || !regular_or_absent("session.lock") { continue; }
        let Ok(lock) = OpenOptions::new().create(true).truncate(false).read(true).write(true).open(dir.join("session.lock")) else { continue };
        if lock.try_lock().is_err() { continue; }
        // Recheck after taking the lock, before reading the legacy files.
        if !fs::symlink_metadata(&dir).is_ok_and(|m| m.file_type().is_dir())
            || !fs::symlink_metadata(dir.join(LEGACY)).is_ok_and(|m| m.file_type().is_file())
            || !regular_or_absent(LEGACY_CHECKPOINT) || !regular_or_absent("session.lock") { continue; }
        let Ok(mut connection) = db::open(root) else { continue };
        let (_, key) = db::place(&dir);
        let _ = migrate_legacy(&mut connection, &key, &dir);
    }
    Ok(())
}
