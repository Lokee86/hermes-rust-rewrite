//! Read-only preflight of a whole upstream profile.
//!
//! The preview reports what a profile import would preserve, transform, skip or
//! leave for the operator to sign in to again, and where each item would land.
//! It never opens a Mercury profile: it only reads the source folder. SQLite
//! databases go through the same private snapshot as conversation import, and
//! every other input is checked for changes across the whole preview.
use super::*;

pub(super) mod messaging;
mod review;
pub use review::ProfileReview;

const MAX_TEXT_BYTES: u64 = 8 * 1024 * 1024;
const MAX_ENTRIES: usize = 20_000;
const ATTEMPTS: usize = 3;

/// What an import would do with one source item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    /// Copied as it is.
    Preserve,
    /// Converted into its Mercury equivalent; the report says how.
    Transform,
    /// Left behind; the report says why.
    Skip,
    /// Holds a credential the preview never reads. The operator adds it again
    /// or signs in again in the Mercury profile.
    SignIn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviewKind {
    Conversation,
    Continuation,
    Project,
    Attachment,
    Persona,
    Memory,
    Skill,
    Routine,
    Settings,
    Credential,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewItem {
    pub kind: PreviewKind,
    /// The same on every preview of the same source item: `upstream:<kind>:<key>`,
    /// where the key is the upstream row id or the profile-relative path.
    pub origin: String,
    pub label: String,
    pub disposition: Disposition,
    /// Where the item lands in the Mercury profile, when it lands anywhere.
    pub destination: Option<String>,
    pub reason: String,
    /// For a project: the folders that become Mercury projects.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub folders: Vec<PathBuf>,
    /// For a conversation: the project folder it continues in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<PathBuf>,
}

/// The plan a profile import consumes. It holds no credential values and no
/// paths beyond the profile-relative ones and the project folders an operator
/// must confirm.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportPreview {
    pub version: u32,
    pub schema_version: Option<i64>,
    pub items: Vec<PreviewItem>,
    /// Digests of the supported attachment files included in this preview.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub attachment_digests: BTreeMap<String, String>,
    /// Bind reviewed persona, note and settings files to their original bytes.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub profile_text_digests: BTreeMap<String, String>,
}

impl ImportPreview {
    pub fn count(&self, disposition: Disposition) -> usize {
        self.items
            .iter()
            .filter(|item| item.disposition == disposition)
            .count()
    }
}

/// Previews importing the upstream profile at `root` without writing to it
/// or to any Mercury profile.
///
/// A profile that keeps changing while it is read is retried, then refused with
/// a request to finish the active turn or close the source app.
pub fn preview_upstream_profile(root: &Path) -> Result<ImportPreview> {
    let root = fs::canonicalize(root).context("Choose an existing upstream profile folder")?;
    ensure!(root.is_dir(), "The upstream profile path must be a folder");
    ensure!(
        root.join("state.db").is_file() || root.join("config.yaml").is_file(),
        "This folder is not an upstream profile: it has neither state.db nor config.yaml"
    );
    stable_read(
        || Ok((profile_stamps(&root)?, messaging::installed_dirs(&root))),
        || read_preview(&root),
    )
}

/// Runs `read` until the inputs `stamps` describes stay the same across it.
/// A file read while the source app rewrites it can fail to parse, so only a failure
/// on unchanged inputs is reported.
fn stable_read<S: PartialEq, T>(
    mut stamps: impl FnMut() -> Result<S>,
    mut read: impl FnMut() -> Result<T>,
) -> Result<T> {
    for _ in 0..ATTEMPTS {
        let before = stamps()?;
        let result = read();
        if before == stamps()? {
            return result;
        }
    }
    bail!(
        "The upstream profile changed during the preview. Finish the active turn or close the source app and retry"
    )
}

fn read_preview(root: &Path) -> Result<ImportPreview> {
    let projects = read_projects(root)?;
    let mut items = vec![];
    let mut schema_version = None;
    if root.join("state.db").is_file() {
        let history = UpstreamHistory::open(&root.join("state.db"))?;
        schema_version = history
            .connection
            .query_row("SELECT version FROM schema_version LIMIT 1", [], |row| {
                row.get(0)
            })
            .ok();
        items.extend(conversation_items(&history, &projects)?);
    }
    items.extend(projects.iter().map(Project::item));
    let mut profile_text_digests = BTreeMap::new();
    items.extend(file_items(root, &mut profile_text_digests)?);
    let mut attachment_digests = BTreeMap::new();
    let mut attachment_bytes = 0;
    for item in items.iter_mut().filter(|item| item.kind == PreviewKind::Attachment) {
        let Some(path) = item.destination.as_deref() else { continue };
        if let Ok(bytes) = attachments::read(root, path)
            && attachment_bytes + bytes.len() <= MAX_TRANSCRIPT_BYTES
        {
            attachment_bytes += bytes.len();
            attachment_digests.insert(path.to_owned(), crate::native_backup::sha256(&bytes));
        } else {
            item.disposition = Disposition::Skip;
            item.destination = None;
            item.reason = "Recover this file manually. The preview could not verify it within the native attachment limits".into();
        }
    }
    items.sort_by(|a, b| a.kind.cmp(&b.kind).then_with(|| a.origin.cmp(&b.origin)));
    Ok(ImportPreview {
        version: 1,
        schema_version,
        items,
        attachment_digests,
        profile_text_digests,
    })
}

/// Stamps of everything the preview reads, so a change anywhere in the profile
/// during the preview is noticed.
fn profile_stamps(root: &Path) -> Result<BTreeMap<PathBuf, Option<Stamp>>> {
    let mut stamps = BTreeMap::new();
    for name in [
        "state.db",
        "state.db-wal",
        "state.db-journal",
        "projects.db",
        "projects.db-wal",
        "projects.db-journal",
        "config.yaml",
        "gateway.json",
        ".env",
        "auth.json",
        "cron/jobs.json",
    ] {
        let path = root.join(name);
        stamps.insert(path.clone(), stamp(&path)?);
    }
    for path in memory::profile_files(root)?.0 {
        let path = root.join(path);
        if fs::symlink_metadata(&path)?.is_file() {
            stamps.insert(path.clone(), stamp(&path)?);
        }
    }
    for directory in ["skills", "attachments"] {
        for path in walk(&root.join(directory), 4)? {
            stamps.insert(path.clone(), stamp(&path)?);
        }
    }
    Ok(stamps)
}

fn conversation_items(history: &UpstreamHistory, projects: &[Project]) -> Result<Vec<PreviewItem>> {
    let Lineage { sessions, origins, continues } = Lineage::read(history)?;
    let by_id: HashMap<&str, &UpstreamSession> = sessions
        .iter()
        .map(|session| (session.id.as_str(), session))
        .collect();
    let skip_reason = |session: &UpstreamSession| skip_reason(session, origins[&session.id]);
    let mut items = vec![];
    for session in &sessions {
        let origin = format!("upstream:session:{}", session.id);
        if continues.contains(&session.id) {
            let root = conversation_root(&session.id, &by_id, &continues)?;
            let skipped = skip_reason(session).or_else(|| {
                skip_reason(by_id[root])
                    .map(|_| "Continues a conversation the import leaves behind")
            });
            items.push(match skipped {
                Some(reason) => PreviewItem {
                    folders: vec![],
                    workspace: None,
                    kind: PreviewKind::Continuation,
                    origin,
                    label: session_label(session),
                    disposition: Disposition::Skip,
                    destination: None,
                    reason: reason.into(),
                },
                None => PreviewItem {
                    folders: vec![],
                    workspace: None,
                    kind: PreviewKind::Continuation,
                    origin,
                    label: session_label(session),
                    disposition: Disposition::Transform,
                    destination: Some(format!("upstream:session:{root}")),
                    reason:
                        "Continues a compressed conversation; it is joined into that conversation"
                            .into(),
                },
            });
            continue;
        }
        let (disposition, mut reason) = match skip_reason(session) {
            Some(reason) => (Disposition::Skip, reason.to_owned()),
            None => (
                Disposition::Transform,
                "Text and tool history become a native conversation; the original rows are kept beside it"
                    .to_owned(),
            ),
        };
        let workspace = session
            .cwd
            .as_deref()
            .filter(|_| disposition == Disposition::Transform)
            .and_then(|cwd| projects.iter().find_map(|project| project.folder_for(cwd)));
        let destination = (disposition == Disposition::Transform).then(|| match &workspace {
            Some((project, _)) => format!("conversation in project {project}"),
            None => "conversation".to_owned(),
        });
        let workspace = workspace.map(|(_, folder)| folder).or_else(|| {
            let unavailable = session.cwd.as_ref()
                .filter(|folder| disposition == Disposition::Transform && !folder.is_dir());
            if unavailable.is_some() {
                reason.push_str(". Remap the unavailable workspace or continue without a project");
            }
            unavailable.cloned()
        });
        items.push(PreviewItem {
            folders: vec![],
            workspace,
            kind: PreviewKind::Conversation,
            origin,
            label: session_label(session),
            disposition,
            destination,
            reason,
        });
    }
    Ok(items)
}

/// Why a session is not offered as a conversation, when it is not.
fn skip_reason(session: &UpstreamSession, origin: Origin) -> Option<&'static str> {
    if origin.worker || session.source == "tool" {
        Some("A subagent run, not a conversation of its own")
    } else if session.hidden {
        Some("Hidden in the source profile, so it is not offered as a conversation")
    } else {
        None
    }
}

fn session_label(session: &UpstreamSession) -> String {
    if session.title.trim().is_empty() {
        "Untitled conversation".into()
    } else {
        session.title.clone()
    }
}

fn conversation_root<'a>(
    id: &'a str,
    by_id: &HashMap<&'a str, &'a UpstreamSession>,
    continues: &HashSet<String>,
) -> Result<&'a str> {
    let mut current = id;
    for _ in 0..1000 {
        if !continues.contains(current) {
            return Ok(current);
        }
        current = by_id
            .get(current)
            .and_then(|session| session.parent_session_id.as_deref())
            .and_then(|parent| by_id.get_key_value(parent).map(|(key, _)| *key))
            .context("An upstream compression continuation names a missing conversation")?;
    }
    bail!("Invalid or excessively deep upstream compression lineage")
}


struct Project {
    id: String,
    name: String,
    archived: bool,
    folders: Vec<PathBuf>,
}

impl Project {
    fn existing(&self) -> Vec<&PathBuf> {
        self.folders.iter().filter(|path| path.is_dir()).collect()
    }

    /// The project's name and the deepest of its kept folders that holds `cwd`.
    fn folder_for(&self, cwd: &Path) -> Option<(String, PathBuf)> {
        if self.archived {
            return None;
        }
        self.existing()
            .into_iter()
            .filter(|folder| cwd.starts_with(folder))
            .max_by_key(|folder| folder.components().count())
            .map(|folder| (self.name.clone(), folder.clone()))
    }

    fn item(&self) -> PreviewItem {
        let existing = self.existing();
        let (disposition, destination, reason) = if self.archived {
            (Disposition::Skip, None, "Archived in the source profile".to_owned())
        } else if existing.is_empty() {
            (
                Disposition::Skip,
                None,
                "None of its folders exist on this computer".to_owned(),
            )
        } else if existing.len() < self.folders.len() {
            (
                Disposition::Transform,
                Some(folder_list(&existing)),
                format!(
                    "{} of its {} folders are missing on this computer and are left out",
                    self.folders.len() - existing.len(),
                    self.folders.len()
                ),
            )
        } else {
            (
                Disposition::Preserve,
                Some(folder_list(&existing)),
                "Each folder becomes a Mercury project folder".to_owned(),
            )
        };
        PreviewItem {
            folders: if disposition == Disposition::Skip {
                vec![]
            } else {
                existing.into_iter().cloned().collect()
            },
            workspace: None,
            kind: PreviewKind::Project,
            origin: format!("upstream:project:{}", self.id),
            label: self.name.clone(),
            disposition,
            destination,
            reason,
        }
    }
}

fn folder_list(folders: &[&PathBuf]) -> String {
    folders
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

fn read_projects(root: &Path) -> Result<Vec<Project>> {
    let database = root.join("projects.db");
    if !database.is_file() {
        return Ok(vec![]);
    }
    let snapshot = stable_snapshot(&database)?;
    let connection = Connection::open_with_flags(
        snapshot.path().join("state.db"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .context("Could not open the read-only upstream projects snapshot")?;
    connection.execute_batch("PRAGMA query_only = ON; PRAGMA trusted_schema = OFF;")?;
    let columns = table_columns(&connection, "projects")?;
    for column in ["id", "name"] {
        ensure!(
            columns.contains(column),
            "Unsupported upstream projects schema: projects.{column} is missing"
        );
    }
    let archived = if columns.contains("archived") {
        "archived"
    } else {
        "0"
    };
    let primary = if columns.contains("primary_path") {
        "primary_path"
    } else {
        "NULL"
    };
    let mut statement = connection.prepare(&format!(
        "SELECT id, name, {archived}, {primary} FROM projects ORDER BY id"
    ))?;
    let mut rows = statement.query([])?;
    let mut projects = vec![];
    while let Some(row) = rows.next()? {
        ensure!(
            projects.len() < MAX_ENTRIES,
            "This profile has more than {MAX_ENTRIES} projects"
        );
        let primary: Option<String> = row.get(3)?;
        projects.push(Project {
            id: row.get(0)?,
            name: row.get(1)?,
            archived: row.get::<_, i64>(2)? != 0,
            folders: primary.into_iter().map(PathBuf::from).collect(),
        });
    }
    let has_folders = connection
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'project_folders'",
            [],
            |_| Ok(()),
        )
        .is_ok();
    if has_folders {
        // Keep the projects in query order and map each ID to its first row,
        // including when an older database lacks the primary key constraint.
        let mut by_id = HashMap::with_capacity(projects.len());
        for project in &mut projects {
            by_id
                .entry(project.id.as_str())
                .or_insert(&mut project.folders);
        }
        let mut statement = connection
            .prepare("SELECT project_id, path FROM project_folders ORDER BY project_id, path")?;
        let mut rows = statement.query([])?;
        let mut seen = 0;
        while let Some(row) = rows.next()? {
            seen += 1;
            ensure!(
                seen <= MAX_ENTRIES,
                "This profile has more than {MAX_ENTRIES} project folders"
            );
            let (id, path): (String, String) = (row.get(0)?, row.get(1)?);
            if let Some(folders) = by_id.get_mut(id.as_str()) {
                folders.push(PathBuf::from(path));
            }
        }
        // Retain the primary path and the first spelling of every other
        // path. Only the membership check uses a hash table, never the order.
        for folders in by_id.into_values() {
            let mut unique = HashSet::new();
            folders.retain(|path| unique.insert(path.clone()));
        }
    }
    Ok(projects)
}

fn file_items(root: &Path, digests: &mut BTreeMap<String, String>) -> Result<Vec<PreviewItem>> {
    let mut items = vec![];
    let file =
        |kind, relative: &str, disposition, destination: Option<&str>, reason: &str| PreviewItem {
            folders: vec![],
            workspace: None,
            kind,
            origin: format!("upstream:file:{relative}"),
            label: relative.to_owned(),
            disposition,
            destination: destination.map(str::to_owned),
            reason: reason.to_owned(),
        };
    // Model review and the messaging and skill plans must see the same source bytes.
    let config_bytes = memory::config_bytes(root)?;
    memory::review(root, config_bytes.as_deref(), digests, &mut items)?;
    if let Some(bytes) = config_bytes.as_deref() {
        digests.insert("config.yaml".into(), crate::native_backup::sha256(bytes));
        let mut reason =
            "Supported settings carry over. Choose models and sign in again in Mercury".to_owned();
        match serde_yaml::from_slice::<Value>(bytes) {
            Ok(config) => {
                if let Some(note) = super::settings::model_note(&config) {
                    reason.push_str(". ");
                    reason.push_str(&note);
                }
            }
            Err(_) => reason = super::settings::INVALID_CONFIG.into(),
        }
        items.push(file(
            PreviewKind::Settings,
            "config.yaml",
            Disposition::Transform,
            Some("profile settings"),
            &reason,
        ));
    }
    if root.join("auth.json").is_file() {
        items.push(file(
            PreviewKind::Credential,
            "auth.json",
            Disposition::SignIn,
            None,
            "Provider sign-ins are not transferred; sign in again in Mercury",
        ));
    }
    let config = config_bytes
        .and_then(|bytes| serde_yaml::from_slice::<serde_yaml::Value>(&bytes).ok())
        .unwrap_or_default();
    items.extend(messaging::items(root, &config, digests)?);
    for path in walk(&root.join("attachments"), 4)? {
        let relative = relative(root, &path);
        items.push(file(
            PreviewKind::Attachment,
            &relative,
            Disposition::Preserve,
            Some(&relative),
            "The attached file is copied into the profile",
        ));
    }
    let disabled = disabled_skills(&config);
    for path in walk(&root.join("skills"), 4)? {
        if path.file_name().is_some_and(|name| name == "SKILL.md") {
            let skill = relative(root, path.parent().unwrap_or(root));
            let label = skill.trim_start_matches("skills/").to_owned();
            let off = !disabled.is_empty()
                && skill_names(&path, &label)
                    .iter()
                    .any(|name| disabled.contains(name));
            let (disposition, destination, reason) = if off {
                (
                    Disposition::Skip,
                    None,
                    "This skill is turned off in the source profile. Enable it there and import again.",
                )
            } else {
                (
                    Disposition::Preserve,
                    Some(skill.clone()),
                    "Skill files are staged for review. A new skill stays inactive until approved",
                )
            };
            items.push(PreviewItem {
                folders: vec![],
                workspace: None,
                kind: PreviewKind::Skill,
                origin: format!("upstream:skill:{skill}"),
                label,
                disposition,
                destination,
                reason: reason.into(),
            });
        }
    }
    mark_skill_conflicts(&mut items);
    items.extend(routine_items(&root.join("cron/jobs.json"))?);
    for (name, reason) in [
        ("cache", "Cached downloads are fetched again when needed"),
        ("logs", "Logs stay on the source computer"),
    ] {
        if root.join(name).is_dir() {
            items.push(file(
                PreviewKind::Other,
                name,
                Disposition::Skip,
                None,
                reason,
            ));
        }
    }
    Ok(items)
}

fn relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .components()
        .map(|part| part.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

// Managed skills share a flat namespace, even when the source groups them
// into categories. Decide for the whole preview before offering any review.
fn mark_skill_conflicts(items: &mut [PreviewItem]) {
    let mut destinations: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (index, item) in items.iter().enumerate() {
        if item.kind == PreviewKind::Skill && item.disposition != Disposition::Skip {
            let name = managed_skill_name(&item.label);
            destinations.entry(name.to_owned()).or_default().push(index);
        }
    }
    for (name, indices) in destinations {
        if indices.len() < 2 {
            continue;
        }
        for index in indices {
            let item = &mut items[index];
            item.disposition = Disposition::Skip;
            item.destination = None;
            item.reason = format!(
                "Several enabled folders would create the managed skill {name}. Rename or disable the other copies at the source and preview again."
            );
        }
    }
}

pub(super) fn managed_skill_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// The stock profile accepts a list, a name or a stringified list under
/// `skills.disabled`. Its built-in agent skill always stays enabled.
fn disabled_skills(config: &serde_yaml::Value) -> BTreeSet<String> {
    let names = match &config["skills"]["disabled"] {
        serde_yaml::Value::Sequence(names) => names.clone(),
        serde_yaml::Value::String(text) if text.trim_start().starts_with('[') => {
            serde_yaml::from_str(text).unwrap_or_default()
        }
        name @ serde_yaml::Value::String(_) => vec![name.clone()],
        _ => vec![],
    };
    names
        .iter()
        .filter_map(|name| Some(name.as_str()?.trim().to_owned()))
        .filter(|name| !name.is_empty() && name != "hermes-agent")
        .collect()
}

/// The names `skills.disabled` matches a skill by: its declared name, or the folder name when it
/// declares none, and its path inside `skills/`.
fn skill_names(skill_md: &Path, path: &str) -> Vec<String> {
    let declared = fs::read_to_string(skill_md).ok().and_then(|text| {
        let body = text.strip_prefix("---")?;
        let front = &body[..body.find("\n---")?];
        let front: serde_yaml::Value = serde_yaml::from_str(front).ok()?;
        Some(front["name"].as_str()?.trim().to_owned())
    });
    let folder = path.rsplit('/').next().unwrap_or(path).to_owned();
    vec![declared.unwrap_or(folder), path.to_owned()]
}

/// Regular files under `directory`, at most `depth` levels down, in a stable
/// order. Symbolic links are not followed.
fn walk(directory: &Path, depth: usize) -> Result<Vec<PathBuf>> {
    let mut files = vec![];
    if fs::symlink_metadata(directory).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return Ok(files);
    }
    let mut pending = vec![(directory.to_path_buf(), 0)];
    while let Some((current, level)) = pending.pop() {
        let entries = match fs::read_dir(&current) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        for entry in entries {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() && level + 1 < depth {
                pending.push((entry.path(), level + 1));
            } else if kind.is_file() {
                files.push(entry.path());
                ensure!(
                    files.len() <= MAX_ENTRIES,
                    "{} holds more than {MAX_ENTRIES} files",
                    directory.file_name().unwrap_or_default().to_string_lossy()
                );
            }
        }
    }
    files.sort();
    Ok(files)
}

fn read_small(path: &Path) -> Result<Option<Vec<u8>>> {
    let Some(state) = stamp(path)? else {
        return Ok(None);
    };
    ensure!(
        state.len <= MAX_TEXT_BYTES,
        "{} is larger than the 8 MiB preview limit",
        path.file_name().unwrap_or_default().to_string_lossy()
    );
    Ok(Some(fs::read(path)?))
}

/// Quoted values can span lines. Never mistake a continuation such as
/// base64 ending in '=' for a variable name.
fn env_keys(path: &Path) -> Result<BTreeSet<String>> {
    let mut keys = BTreeSet::new();
    let Some(bytes) = read_small(path)? else {
        return Ok(keys);
    };
    let mut quoted = None;
    for line in String::from_utf8_lossy(&bytes).lines() {
        let (quote, rest) = if let Some(quote) = quoted {
            (quote, line)
        } else {
            let line = line.trim_start();
            if line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let key = key.strip_prefix("export")
                .and_then(|rest| rest.strip_prefix(char::is_whitespace))
                .unwrap_or(key)
                .trim();
            if !key.is_empty() && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                keys.insert(key.to_owned());
            }
            let value = value.trim_start();
            let Some(quote @ ('\'' | '"')) = value.chars().next() else {
                continue;
            };
            quoted = Some(quote);
            (quote, &value[1..])
        };
        let mut chars = rest.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                chars.next();
            } else if c == quote {
                quoted = None;
                break;
            }
        }
    }
    Ok(keys)
}

fn routine_items(path: &Path) -> Result<Vec<PreviewItem>> {
    let Some(bytes) = read_small(path)? else {
        return Ok(vec![]);
    };
    let document: Value = serde_json::from_slice(&bytes)
        .context("cron/jobs.json is not valid JSON; fix or remove it and retry")?;
    let jobs = document
        .get("jobs")
        .unwrap_or(&document)
        .as_array()
        .context("cron/jobs.json does not hold a list of jobs")?;
    ensure!(
        jobs.len() <= MAX_ENTRIES,
        "cron/jobs.json holds more than {MAX_ENTRIES} jobs"
    );
    Ok(jobs
        .iter()
        .enumerate()
        .map(|(index, job)| {
            let id = super::routines::source_id(job, index);
            let name = job
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.trim().is_empty() && super::routines::display_name(name))
                .map_or_else(|| id.clone(), str::to_owned);
            let (destination, reason) = match super::routines::preview_reason(job) {
                Ok(reason) => (Some(format!("routine {name} (paused)")), reason),
                Err(reason) => (None, reason),
            };
            PreviewItem {
                folders: vec![],
                workspace: None,
                kind: PreviewKind::Routine,
                origin: format!("upstream:routine:{id}"),
                label: name.clone(),
                disposition: Disposition::Transform,
                destination,
                reason,
            }
        })
        .collect())
}

#[cfg(test)]
pub(super) mod tests;
