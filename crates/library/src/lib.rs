//! Durable native conversation catalog and explicit, read-only upstream history import.
//!
//! The catalog never holds an engine conversation lock. Callers open the directory
//! returned by [`Library::session_dir`] with `mercury_engine::Session` and call
//! [`Library::touch_session`] after a turn to refresh its title and activity time.
mod bots;
mod branches;
mod candidates;
pub mod distribution;
mod catalog_snapshot;
mod projects;
pub mod webhooks;
pub mod profiles;
pub mod memory_plugin;
pub mod managed;
mod import;
mod lifecycle;
mod native_backup;
mod storage;
mod storage_probe;

pub use import::{
    MessagingPackageStatus,
    Disposition, UpstreamArchive, UpstreamHistory, UpstreamMessage, UpstreamSession, ImportPreview,
    BatchImportReport, ImportReport, PreviewItem, PreviewKind, ProfileReview, ProfileImportReport, preview_upstream_profile, upstream_archive_path,
};
pub use branches::{BranchBusy, BranchOrigin};
pub use catalog_snapshot::CatalogSnapshot;
#[cfg(any(test, feature = "test-support"))]
pub use catalog_snapshot::{catalog_read_count, reset_catalog_read_count};
pub use storage_probe::StorageMark;
pub use bots::{Bot, BotDeletion, Group, RegisteredBot, RosterAudience, BOT_CHAT_TITLE};
pub use lifecycle::{ArchiveFilter, DeletionArchive, DeletionGuard, GuardedDeletion, HistorySearchHit, HistorySearchPage, MemoryDeletionSource, SessionQuery, UnknownSearchProject};
pub use native_backup::{NativeBackupPlan, NativeBackupSummary, NativeRestoreReport, NativeRestoreRequest, NativeRestoreTarget, inspect_native_backup};
pub use storage::{ProfileStorage, StorageTally, expired_web_upload};
pub use projects::{path_depth, path_within};

use anyhow::{Context, Result, bail, ensure};
use chrono::{SecondsFormat, Utc};
use fs2::FileExt;
use mercury_engine::{History, db};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};
use tempfile::NamedTempFile;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProjectFolder {
    pub path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default)]
    pub is_primary: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added_at: Option<String>,
}

/// A repo root recorded from a client-side (desktop) scan via `projects.record_repos`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiscoveredRepo {
    pub root: PathBuf,
    #[serde(default)]
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Project {
    pub id: String,
    pub name: String,
    /// The primary workspace folder, mirrored from `folders` so existing
    /// single-path callers keep working. Older catalogs carry only this field;
    /// `folders` is seeded from it on load (see `migrate_project_folders`).
    pub path: PathBuf,
    /// Archived workspaces stay in the catalog (and keep their chats) but
    /// are marked out of the active list. Missing in older catalogs.
    #[serde(default)]
    pub archived: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub folders: Vec<ProjectFolder>,
}

impl Project {
    /// Attached folders, synthesizing the primary from `path` for a project
    /// that predates folders (or whose folders were all detached).
    pub fn folder_list(&self) -> Vec<ProjectFolder> {
        if self.folders.is_empty() {
            vec![ProjectFolder {
                path: self.path.clone(),
                label: None,
                is_primary: true,
                added_at: None,
            }]
        } else {
            self.folders.clone()
        }
    }

    /// The primary folder path (the primary folder, else the first, else `path`).
    pub fn primary_path(&self) -> PathBuf {
        self.folders
            .iter()
            .find(|folder| folder.is_primary)
            .or_else(|| self.folders.first())
            .map_or_else(|| self.path.clone(), |folder| folder.path.clone())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionSource {
    Native,
    /// A copy of the pre-catalog Rust conversation, preserving its original file.
    LegacyRust,
    #[serde(alias = "hermes")]
    Upstream {
        database: PathBuf,
        session_id: String,
        imported_at: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionSummary {
    pub id: String,
    pub title: String,
    pub project_id: Option<String>,
    pub directory: PathBuf,
    pub created_at: String,
    pub updated_at: String,
    /// Time of the last completed turn. `None` for a chat that has no messages.
    #[serde(default)]
    pub last_active: Option<String>,
    /// The bot whose canonical "Bot Chat" this is. Bot chats stay out of the Sessions list.
    #[serde(default)]
    pub bot: Option<String>,
    /// Retained host ownership of detached or reconstructed transcripts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub member_readable: Option<bool>,
    /// The original roster owner remains bound after the transcript is archived.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roster_audience: Option<RosterAudience>,
    pub source: SessionSource,
    #[serde(default)]
    pub archived: bool,
    /// Hidden chats leave the default list but stay resumable by their owner
    /// (`session.set_hidden`), across the branch lineage.
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub pinned: bool,
    /// The session this chat was branched from (`session.branch`), if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
}

impl SessionSummary {
    /// The desktop sidebar's recency key: last message time, falling back to
    /// creation time (`max(last_active, started_at)` in the original app).
    /// Renaming, pinning and archiving do not move a session.
    pub fn recency(&self) -> &str {
        match &self.last_active {
            Some(active) if active.as_str() > self.created_at.as_str() => active,
            _ => &self.created_at,
        }
    }
    /// A native chat nobody has sent a message in yet.
    pub fn is_empty_draft(&self) -> bool {
        self.last_active.is_none() && matches!(self.source, SessionSource::Native)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SessionRecord {
    id: String,
    title: String,
    project_id: Option<String>,
    created_at: String,
    updated_at: String,
    #[serde(default)]
    last_active: Option<String>,
    #[serde(default)]
    bot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    member_readable: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    roster_audience: Option<RosterAudience>,
    source: SessionSource,
    #[serde(default)]
    archived: bool,
    #[serde(default)]
    hidden: bool,
    #[serde(default)]
    pinned: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent_id: Option<String>,
    /// The conversation this one was branched from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    branched_from: Option<BranchOrigin>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Catalog {
    version: u32,
    projects: Vec<Project>,
    sessions: Vec<SessionRecord>,
    selected_project: Option<String>,
    active_session: Option<String>,
    #[serde(default)]
    pinned_order: Vec<String>,
    #[serde(default)]
    pending_deletion: Vec<String>,
    /// One catalog lock serializes imports. Retry cleanup without blocking profile startup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_import: Option<String>,
    /// Reserved chat folders and completed native restores follow the same transaction as the chat list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_restore: Option<native_backup::Reservation>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    restore_receipts: BTreeMap<String, native_backup::Receipt>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending_memory_deletions: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    memory_deletion_sources: BTreeMap<String, lifecycle::MemoryDeletionSource>,
    /// Repo roots recorded by a client-side scan (`projects.record_repos`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    discovered_repos: Vec<DiscoveredRepo>,
    /// Set once `last_active` has been backfilled for pre-existing sessions.
    #[serde(default)]
    activity_migrated: bool,
    /// Chats whose folder is missing or unsafe, with their place in `sessions`. They are kept out
    /// of each operation and put back when it saves, so one damaged chat never blocks the others.
    #[serde(skip)]
    unavailable: Vec<(usize, SessionRecord)>,
}

impl Default for Catalog {
    fn default() -> Self {
        Self {
            version: 1,
            projects: vec![],
            sessions: vec![],
            selected_project: None,
            active_session: None,
            discovered_repos: vec![],
            pending_import: None,
            pending_restore: None,
            restore_receipts: BTreeMap::new(),
            pinned_order: vec![], pending_deletion:vec![], pending_memory_deletions: vec![], memory_deletion_sources: BTreeMap::new(), activity_migrated: true,
            unavailable: vec![],
        }
    }
}

/// A lightweight handle; clones share an atomically saved, briefly locked catalog.
#[derive(Debug, Clone)]
pub struct Library {
    root: PathBuf,
    /// The id the profile's home recorded when this library opened it, `None` for the default
    /// profile. A save hands it back so a window opened before a delete or rename cannot write into
    /// the folder that took the name afterwards.
    identity: Option<String>,
}

impl Library {
    pub fn open_default() -> Result<Self> {
        Self::open(mercury_engine::Session::default_dir()?)
    }

    pub fn open(root: impl AsRef<Path>) -> Result<Self> { Self::open_holding(root, None) }

    /// Refuse to open a profile whose deletion was recorded and did not finish. The registry
    /// (default) library itself always answers, so the finish operation stays reachable from the
    /// profile list.
    fn refuse_incomplete_deletion(home: &Path) -> Result<()> {
        if profiles::name_for_home(home) != "default" {
            if let Some(registry) = profiles::named_registry(home) {
                mercury_engine::profile_home::check_bot_deletion(&registry, profiles::name_for_home(home))?;
                ensure!(
                    profiles::read_delete_state(&registry, profiles::name_for_home(home)) != Some(profiles::DeleteState::Incomplete),
                    "Deleting {} did not finish and its remaining files are preserved; finish the deletion from the profile list before opening it",
                    profiles::name_for_home(home)
                );
            }
        }
        Ok(())
    }

    /// Resolve `path` for the pre-create check: canonicalize its deepest existing ancestor (real
    /// casing, links resolved) and append the missing tail lexically. A missing profile folder
    /// cannot itself be canonicalized, and creating it first would resurrect the folder before
    /// the check can refuse it.
    fn resolved_for_check(path: &Path) -> Result<PathBuf> {
        let mut existing = path;
        while !existing.exists() {
            match existing.parent() { Some(parent) => existing = parent, None => break }
        }
        if existing.as_os_str().is_empty() { return Ok(path.to_owned()) }
        let mut resolved = fs::canonicalize(existing).context("Could not resolve the native library directory")?;
        // Pushing an empty tail adds a separator. A ready named home skips the
        // second canonicalization, so that would change its byte-based scope.
        if let Ok(tail) = path.strip_prefix(existing)
            && !tail.as_os_str().is_empty()
        {
            resolved.push(tail);
        }
        Ok(resolved)
    }

    /// `held` is the registry lock when the caller already holds it: an export opens the profile it is
    /// archiving, and the open-time recovery reuses that lock instead of waiting for one it owns.
    pub(crate) fn open_holding(root: impl AsRef<Path>, held: Option<&mercury_engine::profile_home::RegistryLock>) -> Result<Self> {
        let root = Self::resolved_for_check(&std::path::absolute(root.as_ref())?)?;
        if held.is_none()
            && mercury_engine::profile_home::is_named_home(&root)
            && let Ok(Some(library)) = Self::open_ready_named(&root)
        {
            return Ok(library);
        }
        let opened = profiles::lock_named_open(&root, held)?;
        fs::create_dir_all(&root).context("Could not create the native library directory")?;
        let root = fs::canonicalize(&root).context("Could not resolve the native library directory")?;
        Self::refuse_incomplete_deletion(&root)?;
        let identity = profiles::named_home_identity(&root)?;
        let library = Self { root, identity };
        let sessions = library.root.join("sessions");
        if sessions.exists() {
            ensure!(
                !fs::symlink_metadata(&sessions)?.file_type().is_symlink(),
                "The library sessions directory must not be a symbolic link"
            );
        }
        fs::create_dir_all(&sessions)?;
        let pending_deletion = library.with_catalog(true, |catalog| {
            // Upgrade the original one-conversation Rust build by copying its
            // transcript. The old conversation and lock file remain untouched.
            if catalog.sessions.is_empty() && !library.has_catalog()? {
                // Read as that build did, with the newest streamed response from its checkpoint.
                let original = mercury_engine::read_original_conversation(&library.root)
                    .context("Could not read the original Rust conversation for catalog migration")?;
                if let Some(history) = original {
                    let mut record = library.new_record(
                        None,
                        title_from_history(&history).as_deref(),
                        SessionSource::LegacyRust,
                    );
                    let directory = library.create_directory(&record.id)?;
                    // Attachments are stored beside their conversation. Copied and checked first,
                    // so the chat is never published without them; the originals stay in place.
                    let copied = history.turns.iter().flat_map(|turn| &turn.attachments).try_for_each(|file| {
                        mercury_engine::Attachment::capture_bytes(&directory, file.name.clone(), &file.data(&library.root)?).map(|_| ())
                    });
                    if let Err(error) = copied.and_then(|()| mercury_engine::create_conversation(&directory, &history)) {
                        let _ = fs::remove_dir_all(&directory);
                        return Err(error);
                    }
                    record.updated_at = record.created_at.clone();
                    catalog.active_session = Some(record.id.clone());
                    catalog.sessions.push(record);
                }
            }
            // A chat's first turn is saved before the catalog records its activity, and a crash in
            // between would leave a chat with turns hidden as empty and reused as a new one.
            let migrating = !catalog.activity_migrated;
            for record in &mut catalog.sessions {
                if record.last_active.is_some() { continue; }
                let has_turns = match record.source {
                    SessionSource::Native => mercury_engine::conversation_turns(&library.root.join("sessions").join(&record.id))
                        .is_ok_and(|turns| turns > 0),
                    _ => migrating,
                };
                if has_turns { record.last_active = Some(record.updated_at.clone()); }
            }
            catalog.activity_migrated = true;
            // A group deletion stopped by an earlier version could leave its chat owned by a group
            // that no longer exists, hidden from every list.
            if catalog.sessions.iter().any(|record| record.bot.as_deref().is_some_and(|owner| owner.starts_with("group:")))
                && let Ok(groups) = library.groups()
            {
                bots::release_group_chats(catalog, &groups);
            }
            Ok(!catalog.pending_deletion.is_empty())
        })?;
        if pending_deletion {
            library.finish_deletions()?;
        }
        // A rename binds the projection after it moves the folder. One interrupted in between
        // leaves the profile named by its old folder, which the memory host refuses; the repair
        // must not stop a profile from opening when the projection is damaged.
        let _ = library.recover_projection_binding(held.or_else(|| opened.last()));
        Ok(library)
    }

    /// A complete named home needs no writes at open. Anything needing setup or repair uses the
    /// registry lock instead, including a catalog or an identity this probe could not read.
    fn open_ready_named(root: &Path) -> Result<Option<Self>> {
        Self::refuse_incomplete_deletion(root)?;
        if !fs::symlink_metadata(root.join("sessions"))?.file_type().is_dir() { return Ok(None) }
        let Some(identity) = mercury_engine::profile_home::identity(root)? else { return Ok(None) };
        let Some(mut db) = db::open_current_read_only(root)? else { return Ok(None) };
        let Some(document) = db::read_document(&mut db, CATALOG)? else { return Ok(None) };
        let mut catalog = Catalog::from_document(&document)?;
        migrate_project_folders(&mut catalog);
        validate_catalog(&catalog)?;
        let library = Self { root: root.to_owned(), identity: Some(identity) };
        if !catalog.activity_migrated || !catalog.pending_deletion.is_empty()
            || library.repair_pending(profiles::registry_root(root)?)
        {
            return Ok(None);
        }
        let groups = catalog.sessions.iter().any(|record| record.bot.as_deref().is_some_and(|owner| owner.starts_with("group:")))
            .then(|| library.groups().ok()).flatten();
        for record in &catalog.sessions {
            let Ok(directory) = library.checked_directory(&record.id) else { continue };
            if record.last_active.is_none() && matches!(record.source, SessionSource::Native)
                && mercury_engine::conversation_may_have_turns(&db, &directory)?
            {
                return Ok(None);
            }
            if let Some(group) = record.bot.as_deref().and_then(|owner| owner.strip_prefix("group:"))
                && groups.as_ref().is_some_and(|groups| !groups.iter().any(|existing| existing.id == group))
            {
                return Ok(None);
            }
        }
        Self::refuse_incomplete_deletion(root)?;
        let current = mercury_engine::profile_home::identity(root)?;
        Ok((current == library.identity).then_some(library))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The id this library read when it opened its profile; `None` for the default profile.
    pub fn identity(&self) -> Option<&str> {
        self.identity.as_deref()
    }

    /// `None` lists every project; `Some(id)` filters to that workspace.
    pub fn sessions(&self, project_id: Option<&str>) -> Result<Vec<SessionSummary>> {
        self.list_sessions(&SessionQuery {
            project_id: project_id.map(str::to_owned),
            ..Default::default()
        })
    }

    /// Sessions eligible for gateway recovery, including hidden bot and group chats.
    pub fn authority_sessions(&self) -> Result<Vec<SessionSummary>> {
        self.with_catalog(false, |catalog| Ok(catalog.sessions.iter().map(|record| self.summary(record)).collect()))
    }

    pub fn create_session(
        &self,
        project_id: Option<&str>,
        title: Option<&str>,
    ) -> Result<SessionSummary> {
        self.create_initialized_session(project_id, title, None, |_| Ok(()))
    }

    pub fn create_initialized_session(
        &self,
        project_id: Option<&str>,
        title: Option<&str>,
        request_key: Option<&str>,
        initialize: impl FnOnce(&SessionSummary) -> Result<()>,
    ) -> Result<SessionSummary> {
        self.create_initialized_session_with_workspace(project_id, title, request_key, |summary, _| initialize(summary))
    }

    /// Publish the catalog entry only after both transcript and owner metadata
    /// are durable. Pass the selected project directory to the initializer.
    pub fn create_initialized_session_with_workspace(
        &self,
        project_id: Option<&str>,
        title: Option<&str>,
        request_key: Option<&str>,
        initialize: impl FnOnce(&SessionSummary, Option<&Path>) -> Result<()>,
    ) -> Result<SessionSummary> {
        self.create_initialized(project_id, title, request_key, true, false, |row, workspace, _| initialize(row, workspace))
    }

    /// Publish a client session. Hidden sessions leave the active chat unchanged.
    pub fn create_client_session(
        &self,
        project_id: Option<&str>,
        title: &str,
        request_key: Option<&str>,
        hidden: bool,
        initialize: impl FnOnce(&SessionSummary, Option<&Path>) -> Result<()>,
    ) -> Result<SessionSummary> {
        self.create_initialized(project_id, Some(title), request_key, !hidden, hidden, |row, workspace, _| initialize(row, workspace))
    }

    /// Create a durable, idempotent conversation for a background producer.
    pub fn create_background_session(
        &self,
        title: &str,
        request_key: &str,
        initialize: impl FnOnce(&SessionSummary) -> Result<()>,
    ) -> Result<SessionSummary> {
        self.create_initialized(None, Some(title), Some(request_key), false, false, |summary, _, _| initialize(summary))
    }

    /// Initialize only a newly allocated directory under the catalog lock.
    /// A retry must validate the existing owner metadata before using the session.
    pub fn create_background_session_once(
        &self,
        title: &str,
        request_key: &str,
        initialize: impl FnOnce(&SessionSummary) -> Result<()>,
    ) -> Result<SessionSummary> {
        self.create_initialized(None, Some(title), Some(request_key), false, false, |summary, _, fresh| {
            if !fresh { return Ok(()); }
            initialize(summary).inspect_err(|_| {
                // A rejected request may leave an empty directory. Never remove stored files.
                let _ = fs::remove_dir(&summary.directory);
            })
        })
    }

    /// Fork `source_id` into a new chat in the same project, copying its saved
    /// transcript and attachment blobs. `count` keeps only the first `count`
    /// turns (`None` or 0 copies the whole history). A `request_key` makes the
    /// branch idempotent: retrying with the same key returns the same child.
    pub fn branch_session_keyed(
        &self,
        source_id: &str,
        title: Option<&str>,
        count: Option<usize>,
        request_key: Option<&str>,
    ) -> Result<SessionSummary> {
        self.branch_session_keyed_with_status(source_id, title, count, request_key)
            .map(|(summary, _)| summary)
    }

    /// Return the child and whether this invocation created it. Only the
    /// creating invocation owns cleanup when a later step fails.
    pub fn branch_session_keyed_with_status(
        &self,
        source_id: &str,
        title: Option<&str>,
        count: Option<usize>,
        request_key: Option<&str>,
    ) -> Result<(SessionSummary, bool)> {
        self.with_catalog(true, |catalog| {
            let source = find_session(catalog, source_id)?.clone();
            // Roster chats (bot or group) carry a restricted audience the
            // branch record cannot preserve: new_record clears bot and
            // roster_audience, which would widen a private copied history
            // to General member access. Refuse like upstream branch_session.
            ensure!(
                source.bot.is_none() && source.roster_audience.is_none(),
                "Cannot branch a bot or group chat"
            );
            let deterministic_id = request_key.map(|key| {
                use std::fmt::Write as _;
                let digest = ring::digest::digest(
                    &ring::digest::SHA256,
                    format!("{source_id}\0{key}").as_bytes(),
                );
                let mut id = String::from("session-branch-");
                for byte in digest.as_ref() {
                    write!(&mut id, "{byte:02x}").unwrap();
                }
                id
            });
            if let Some(id) = &deterministic_id
                && let Some(existing) = catalog.sessions.iter().find(|record| &record.id == id)
            {
                return Ok((self.summary(existing), false));
            }
            // An idempotent retry returned above never reaches here.
            ensure_branch_capacity(catalog, source_id)?;
            let source_dir = self.checked_directory(source_id)?;
            let (mut history, _) = mercury_engine::saved_conversation(&source_dir)?
                .context("nothing to branch — send a message first")?;
            history.turns.retain(|turn| {
                !turn.prompt.trim().is_empty()
                    || !turn.entries.is_empty()
                    || !turn.attachments.is_empty()
            });
            ensure!(
                !history.turns.is_empty(),
                "nothing to branch — send a message first"
            );
            if let Some(count) = count.filter(|count| *count > 0) {
                history.rewind(count);
            }
            branches::ensure_settled(&history)?;
            let title = title
                .map(normalize_title)
                .filter(|title| !title.is_empty())
                .map_or_else(|| next_lineage_title(catalog, &source.title), Ok)?;
            let mut record = self.new_record(
                source.project_id.as_deref(),
                Some(&title),
                SessionSource::Native,
            );
            if let Some(id) = deterministic_id {
                record.id = id;
            }
            record.parent_id = Some(source_id.to_owned());
            record.branched_from = Some(BranchOrigin {
                session: source_id.to_owned(),
                turns: history.turns.len(),
            });
            record.member_readable = source.member_readable;
            // A branch of a hidden or archived chat stays hidden or archived:
            // copying must not resurface a chat its owner put away.
            record.hidden = source.hidden;
            record.archived = source.archived;
            record.last_active = source.last_active.clone();
            let directory = self.create_directory(&record.id).map_err(|error| {
                let kind = error.downcast_ref::<std::io::Error>().map(std::io::Error::kind);
                match (request_key, kind) {
                    (Some(_), Some(std::io::ErrorKind::AlreadyExists)) => error.context(
                        "Unpublished branch directory exists. Retry with a new branch request ID",
                    ),
                    _ => error,
                }
            })?;
            // Attachments are stored beside their conversation and addressed by
            // content digest, so re-capturing the same bytes keeps every
            // reference in the copied history valid. Checked before the chat
            // is published, and the directory is removed on failure.
            let secured = history
                .turns
                .iter()
                .flat_map(|turn| &turn.attachments)
                .try_for_each(|file| {
                    mercury_engine::Attachment::capture_bytes(
                        &directory,
                        file.name.clone(),
                        &file.data(&source_dir)?,
                    )
                    .map(|_| ())
                })
                .and_then(|()| mercury_engine::create_conversation(&directory, &history));
            if let Err(error) = secured {
                let _ = fs::remove_dir_all(&directory);
                return Err(error);
            }
            let summary = self.summary(&record);
            if !record.archived {
                catalog.active_session = Some(record.id.clone());
                catalog.selected_project = record.project_id.clone();
            }
            catalog.sessions.push(record);
            Ok((summary, true))
        })
    }

    fn create_initialized(
        &self,
        project_id: Option<&str>,
        title: Option<&str>,
        request_key: Option<&str>,
        activate: bool,
        hidden: bool,
        initialize: impl FnOnce(&SessionSummary, Option<&Path>, bool) -> Result<()>,
    ) -> Result<SessionSummary> {
        let default_project = if activate && project_id.is_none() { self.default_project()? } else { None };
        let project_id=project_id.or_else(||default_project.as_ref().map(|p|p.id.as_str()));
        self.with_catalog(true, |catalog| {
            let workspace = project_id.map(|id| ensure_project(catalog, id).map(|project| project.path.clone())).transpose()?;
            if request_key.is_none() && title.is_none() && let Some(existing) = catalog.sessions.iter().find(|record| {
                record.last_active.is_none() && record.bot.is_none() && matches!(record.source, SessionSource::Native) && !record.archived && !record.hidden && !record.pinned
                    && record.title == "New chat" && record.project_id.as_deref() == project_id
                    && mercury_engine::has_conversation(&self.root.join("sessions").join(&record.id)).unwrap_or(false)
                    && mercury_engine::conversation_turns(&self.root.join("sessions").join(&record.id)).is_ok_and(|turns| turns == 0)
            }) {
                let summary = self.summary(existing);
                catalog.active_session = Some(existing.id.clone());
                catalog.selected_project = existing.project_id.clone();
                return Ok(summary);
            }
            let mut record = self.new_record(project_id, title, SessionSource::Native);
            record.hidden = hidden;
            if let Some(key) = request_key {
                use std::fmt::Write;
                let digest = ring::digest::digest(&ring::digest::SHA256,key.as_bytes());
                let mut id = String::from("session-create-");
                for byte in digest.as_ref() { write!(&mut id,"{byte:02x}")?; }
                record.id = id;
                if let Some(existing) = catalog.sessions.iter().find(|existing| existing.id==record.id) {
                    let summary = self.summary(existing);
                    initialize(&summary, workspace.as_deref(), false)?;
                    return Ok(summary);
                }
            }
            let reuse = request_key.is_some() && self.root.join("sessions").join(&record.id).exists();
            let directory = if reuse {
                self.checked_directory(&record.id)?
            } else {
                self.create_directory(&record.id)?
            };
            let summary = self.summary(&record);
            initialize(&summary, workspace.as_deref(), !reuse)?;
            if !mercury_engine::has_conversation(&directory)? { mercury_engine::create_conversation(&directory, &History::default())?; }
            if activate {
                catalog.active_session = Some(record.id.clone());
                catalog.selected_project = record.project_id.clone();
            }
            catalog.sessions.push(record);
            Ok(summary)
        })
    }

    pub fn rename_session(&self, id: &str, title: &str) -> Result<SessionSummary> {
        let title = title.trim();
        ensure!(!title.is_empty(), "A conversation title cannot be empty");
        ensure!(
            title.chars().count() <= 200,
            "A conversation title must contain at most 200 characters"
        );
        self.with_catalog(true, |catalog| {
            let session = find_session_mut(catalog, id)?;
            session.title = title.to_owned();
            session.updated_at = now();
            Ok(self.summary(session))
        })
    }

    pub fn touch_session(&self, id: &str) -> Result<SessionSummary> {
        self.with_session_record(id, true, |session, directory| {
            let (history, _) = mercury_engine::saved_conversation(directory)?
                .context("Could not refresh the conversation title")?;
            if session.title == "New chat" && let Some(title) = title_from_history(&history) {
                session.title = title;
            }
            let stamp = now();
            if !history.turns.is_empty() { session.last_active = Some(stamp.clone()); }
            session.updated_at = stamp;
            Ok(self.summary(session))
        })
    }

    pub fn session(&self, id: &str) -> Result<SessionSummary> {
        self.with_session_record(id, false, |session, _| Ok(self.summary(session)))
    }

    pub fn session_dir(&self, id: &str) -> Result<PathBuf> {
        self.with_session_record(id, false, |_, directory| Ok(directory.to_path_buf()))
    }

    pub fn workspace_for_session(&self, id: &str) -> Result<Option<PathBuf>> {
        self.holding_catalog(|| {
            let Some(db_handle) = self.catalog_database()? else {
                return self.locked_catalog(false, |catalog| {
                    let session = find_session(catalog, id)?;
                    session
                        .project_id
                        .as_deref()
                        .map(|id| ensure_project(catalog, id).map(|project| project.path.clone()))
                        .transpose()
                });
            };
            let (session, _) = self.one_session(&db_handle, id)?;
            let Some(project_id) = session.project_id.as_deref() else { return Ok(None) };
            Ok(Some(self.one_project(&db_handle, project_id)?.path))
        })
    }

    /// Apply `f` to one session record taken straight from the database catalog, checking
    /// only its own folder instead of decoding, validating and checking every other chat.
    /// A profile whose catalog is still `library.json` (or has none) uses the full path.
    fn with_session_record<T>(
        &self,
        id: &str,
        save: bool,
        f: impl FnOnce(&mut SessionRecord, &Path) -> Result<T>,
    ) -> Result<T> {
        self.holding_catalog(|| {
            let Some(mut db_handle) = self.catalog_database()? else {
                return self.locked_catalog(save, |catalog| {
                    let session = find_session_mut(catalog, id)?;
                    let directory = self.checked_directory(&session.id)?;
                    f(session, &directory)
                });
            };
            let (mut session, directory) = self.one_session(&db_handle, id)?;
            let result = f(&mut session, &directory)?;
            if save {
                let body = serde_json::to_string(&session)?;
                #[cfg(test)]
                catalog_probe::bump(&catalog_probe::ROWS_SAVED);
                db::rewrite_record(&mut db_handle, CATALOG, "session", id, &body)?;
            }
            Ok(result)
        })
    }

    /// Open the profile's database for one catalog access, never decoding the whole catalog.
    fn catalog_database(&self) -> Result<Option<Connection>> {
        #[derive(Deserialize)]
        struct Header {
            version: u32,
        }

        #[cfg(test)]
        catalog_probe::bump(&catalog_probe::DB_OPENS);
        let db = db::open(&self.root)?;
        let Some(body) = db::document_body(&db, CATALOG)? else { return Ok(None) };
        let header: Header = serde_json::from_str(&body).context("Could not read the native conversation catalog")?;
        validate_version(header.version)?;
        Ok(Some(db))
    }

    /// One session record and its folder, read without decoding the rest of the catalog.
    fn one_session(&self, db_handle: &Connection, id: &str) -> Result<(SessionRecord, PathBuf)> {
        #[cfg(test)]
        catalog_probe::bump(&catalog_probe::RECORD_LOADS);
        let Some(body) = db::read_record(db_handle, CATALOG, "session", id)? else {
            return Err(anyhow::anyhow!("Conversation does not exist in this library"));
        };
        let record: SessionRecord = serde_json::from_str(&body)
            .context("Could not read the native conversation catalog")?;
        ensure!(record.id == id, "Conversation does not exist in this library");
        match self.checked_directory(&record.id) {
            Ok(directory) => Ok((record, directory)),
            Err(_) => Err(anyhow::anyhow!("This conversation's folder is missing or damaged")),
        }
    }

    /// One workspace record, read without decoding the rest of the catalog.
    fn one_project(&self, db_handle: &Connection, id: &str) -> Result<Project> {
        self.project_record(db_handle, id)?.context("Workspace does not exist in this library")
    }

    fn project_record(&self, db_handle: &Connection, id: &str) -> Result<Option<Project>> {
        #[cfg(test)]
        catalog_probe::bump(&catalog_probe::RECORD_LOADS);
        let Some(body) = db::read_record(db_handle, CATALOG, "project", id)? else {
            return Ok(None);
        };
        let mut project: Project = serde_json::from_str(&body)
            .context("Could not read the native conversation catalog")?;
        ensure!(project.id == id, "Workspace does not exist in this library");
        migrate_project(&mut project);
        validate_projects(std::slice::from_ref(&project))?;
        Ok(Some(project))
    }

    pub fn active_session(&self) -> Result<Option<SessionSummary>> {
        self.with_catalog(false, |catalog| {
            catalog
                .active_session
                .as_deref()
                .filter(|id| !catalog.unavailable.iter().any(|(_, record)| record.id == *id))
                .map(|id| find_session(catalog, id).map(|session| self.summary(session)))
                .transpose()
        })
    }

    pub fn select_session(&self, id: &str) -> Result<()> {
        self.with_catalog(true, |catalog| {
            let project_id = find_session(catalog, id)?.project_id.clone();
            self.checked_directory(id)?;
            catalog.active_session = Some(id.to_owned());
            catalog.selected_project = project_id;
            Ok(())
        })
    }

    pub fn projects(&self) -> Result<Vec<Project>> {
        self.with_catalog(false, |catalog| Ok(catalog.projects.clone()))
    }

    /// One workspace record, read without decoding or checking the rest of the catalog.
    /// A profile whose catalog is still `library.json` (or has none) uses the full path.
    pub fn project(&self, id: &str) -> Result<Option<Project>> {
        self.holding_catalog(|| {
            let Some(db_handle) = self.catalog_database()? else {
                return self.locked_catalog(false, |catalog| {
                    Ok(catalog.projects.iter().find(|project| project.id == id).cloned())
                });
            };
            self.project_record(&db_handle, id)
        })
    }

    pub fn add_project(&self, path: &Path) -> Result<Project> {
        self.create_project(path, None, false)
    }

    /// Add a workspace, optionally naming and selecting it, as one change: a name that is refused
    /// leaves no project behind. Deduplication is by any attached folder (see
    /// `create_project_with_folders`), not only by the primary path.
    pub fn create_project(&self, path: &Path, name: Option<&str>, select: bool) -> Result<Project> {
        self.create_project_with_folders(path, name, select, &[])
    }

    pub fn rename_project(&self, id: &str, name: &str) -> Result<Project> {
        let name = project_name(name)?;
        self.with_catalog(true, |catalog| {
            let project = catalog.projects.iter_mut().find(|project| project.id == id)
                .context("Workspace does not exist in this library")?;
            project.name = name.to_owned();
            Ok(project.clone())
        })
    }

    /// Move a workspace one place up or down the list; at either end it stays where it is.
    pub fn move_project(&self, id: &str, up: bool) -> Result<Vec<Project>> {
        self.with_catalog(true, |catalog| {
            let index = catalog.projects.iter().position(|project| project.id == id)
                .context("Workspace does not exist in this library")?;
            let target = if up { index.checked_sub(1) } else { Some(index + 1).filter(|next| *next < catalog.projects.len()) };
            if let Some(target) = target { catalog.projects.swap(index, target); }
            Ok(catalog.projects.clone())
        })
    }

    /// Remove a workspace from the catalog, answering the remaining list. Its chats stay,
    /// detached to no project, and a selection naming it is cleared: the catalog validates
    /// that every reference resolves.
    /// Validate every affected chat under the catalog lock before detaching it.
    /// Missing or unsafe directories are passed as None and must never be opened.
    pub fn delete_project(&self, id: &str, check_detach: impl Fn(Option<&Path>) -> Result<()>) -> Result<Vec<Project>> {
        self.with_catalog(true, |catalog| {
            ensure_project(catalog, id)?;
            catalog.projects.retain(|project| project.id != id);
            if catalog.selected_project.as_deref() == Some(id) {
                catalog.selected_project = None;
            }
            for session in &mut catalog.sessions {
                if session.project_id.as_deref() == Some(id) {
                    check_detach(Some(&self.checked_directory(&session.id)?))?;
                    session.project_id = None;
                }
            }
            // Chats whose folder is missing ride out the save in `unavailable`; detach them
            // too, or validation would refuse the reinserted records.
            for (_, record) in &mut catalog.unavailable {
                if record.project_id.as_deref() == Some(id) {
                    check_detach(None)?;
                    record.project_id = None;
                }
            }
            Ok(catalog.projects.clone())
        })
    }

    /// Mark a workspace archived (or restore it), answering the full list.
    /// Unlike deletion the project and its chats stay linked in the catalog,
    /// and a selection naming it is left untouched.
    pub fn set_project_archived(&self, id: &str, archived: bool) -> Result<Vec<Project>> {
        self.with_catalog(true, |catalog| {
            let project = catalog.projects.iter_mut().find(|project| project.id == id)
                .context("Workspace does not exist in this library")?;
            project.archived = archived;
            Ok(catalog.projects.clone())
        })
    }

    /// Materialize the default workspace before preparing a new session.
    pub fn default_project(&self) -> Result<Option<Project>> {
        mercury_engine::settings::ProfileSettings::load(&self.root)?.default_directory
            .map(|path| self.add_project(&path)).transpose()
    }

    pub fn select_project(&self, id: Option<&str>) -> Result<()> {
        self.with_catalog(true, |catalog| {
            if let Some(id) = id {
                ensure_project(catalog, id)?;
            }
            select_in(catalog, id);
            Ok(())
        })
    }

    pub fn selected_project(&self) -> Result<Option<Project>> {
        self.with_catalog(false, |catalog| {
            catalog
                .selected_project
                .as_deref()
                .map(|id| ensure_project(catalog, id).cloned())
                .transpose()
        })
    }

    fn new_record(
        &self,
        project_id: Option<&str>,
        title: Option<&str>,
        source: SessionSource,
    ) -> SessionRecord {
        let timestamp = now();
        let title = title
            .map(normalize_title)
            .filter(|title| !title.is_empty())
            .unwrap_or_else(|| "New chat".to_owned());
        SessionRecord {
            id: new_id("chat"),
            title,
            project_id: project_id.map(str::to_owned),
            created_at: timestamp.clone(),
            last_active: (!matches!(source, SessionSource::Native)).then(|| timestamp.clone()),
            bot: None,
            member_readable: Some(true),
            roster_audience: None,
            updated_at: timestamp,
            source,
            archived: false,
            hidden: false,
            pinned: false,
            parent_id: None,
            branched_from: None,
        }
    }

    fn create_directory(&self, id: &str) -> Result<PathBuf> {
        self.create_directory_tracked(id, &mut false)
    }

    fn create_directory_tracked(&self, id: &str, created: &mut bool) -> Result<PathBuf> {
        let directory = self.root.join("sessions").join(id);
        fs::create_dir(&directory).context("Could not create the conversation directory")?;
        // The importer owns cleanup even if setting permissions or syncing fails.
        *created = true;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
            File::open(self.root.join("sessions"))?.sync_all()?;
        }
        Ok(directory)
    }

    fn checked_directory(&self, id: &str) -> Result<PathBuf> {
        #[cfg(test)]
        catalog_probe::bump(&catalog_probe::DIRECTORY_CHECKS);
        ensure!(safe_id(id), "Invalid native conversation identifier");
        let directory = self.root.join("sessions").join(id);
        #[cfg(test)]
        storage_probe::DIRECTORY_CHECKS.with(|checks| checks.set(checks.get() + 1));
        ensure!(
            !fs::symlink_metadata(&directory)
                .context("The conversation directory is missing")?
                .file_type()
                .is_symlink(),
            "The conversation directory must not be a symbolic link"
        );
        ensure!(
            directory.is_dir(),
            "The conversation path is not a directory"
        );
        Ok(directory)
    }

    fn summary(&self, record: &SessionRecord) -> SessionSummary {
        SessionSummary {
            id: record.id.clone(),
            title: record.title.clone(),
            project_id: record.project_id.clone(),
            directory: self.root.join("sessions").join(&record.id),
            created_at: record.created_at.clone(),
            updated_at: record.updated_at.clone(),
            last_active: record.last_active.clone(),
            bot: record.bot.clone(),
            member_readable: record.member_readable,
            roster_audience: record.roster_audience.clone(),
            source: record.source.clone(),
            archived: record.archived,
            hidden: record.hidden,
            pinned: record.pinned,
            parent_id: record.parent_id.clone(),
        }
    }

    /// Run `f` while no one can change this library's catalog.
    pub(crate) fn holding_catalog<T>(&self, f: impl FnOnce() -> Result<T>) -> Result<T> {
        let lock = OpenOptions::new().create(true).truncate(false).read(true).write(true).open(self.root.join("library.lock"))?;
        lock.lock_exclusive().context("Could not lock the native conversation catalog")?;
        f()
    }

    /// Validate an offline profile copy before publishing a native root move.
    pub fn validate_staged_catalog(root: &Path) -> Result<()> {
        if root.join(db::FILE).try_exists()? || root.join("library.json").try_exists()? {
            let library = Self { root: root.to_owned(), identity: None };
            library.with_catalog(false, |_| Ok(()))?;
        }
        Ok(())
    }

    fn with_catalog<T>(&self, save: bool, f: impl FnOnce(&mut Catalog) -> Result<T>) -> Result<T> {
        self.holding_catalog(|| self.locked_catalog(save, f))
    }

    /// Caller holds `library.lock` through `holding_catalog`.
    fn locked_catalog<T>(&self, save: bool, f: impl FnOnce(&mut Catalog) -> Result<T>) -> Result<T> {
        #[cfg(any(test, feature = "test-support"))]
        catalog_snapshot::record_catalog_read(&self.root);
        let mut db = db::open(&self.root)?;
        let saved = db::read_document(&mut db, CATALOG)?;
        // The catalog was this file before the database.
        let legacy = self.root.join("library.json");
        let mut catalog = match &saved {
            Some(document) => Catalog::from_document(document)?,
            None => match File::open(&legacy) {
                Ok(file) => serde_json::from_reader(file)
                    .context("Could not read the native conversation catalog")?,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Catalog::default(),
                Err(error) => {
                    return Err(error).context("Could not open the native conversation catalog");
                }
            },
        };
        migrate_project_folders(&mut catalog);
        validate_catalog(&catalog)?;
        let mut index = 0;
        catalog.sessions.retain(|session| {
            index += 1;
            let usable = self.checked_directory(&session.id).is_ok();
            if !usable { catalog.unavailable.push((index - 1, session.clone())); }
            usable
        });
        let result = f(&mut catalog)?;
        if save {
            for (index, record) in std::mem::take(&mut catalog.unavailable) {
                if !catalog.sessions.iter().any(|session| session.id == record.id) {
                    let index = index.min(catalog.sessions.len());
                    catalog.sessions.insert(index, record);
                }
            }
            migrate_project_folders(&mut catalog);
            validate_catalog(&catalog)?;
            db::write_document(&mut db, CATALOG, saved.as_ref(), &catalog.to_document()?)
                .context("Could not save the native conversation catalog")?;
            if saved.is_none() {
                db::retire(&legacy);
            }
        }
        Ok(result)
    }

    fn has_catalog(&self) -> Result<bool> {
        Ok(db::document_revision(&self.root, CATALOG)?.is_some() || self.root.join("library.json").exists())
    }

    /// Changes whenever the catalog does, in this process or another.
    pub fn catalog_revision(&self) -> Option<i64> {
        db::document_revision(&self.root, CATALOG).ok().flatten()
    }
}

const CATALOG: &str = "catalog";

/// How many chats a profile has.
pub(crate) fn session_count(root: &Path) -> usize {
    match db::record_count(root, CATALOG, "session") {
        Ok(Some(count)) => count,
        // Not opened since its catalog was a file.
        Ok(None) => fs::read(root.join("library.json")).ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .and_then(|catalog| catalog["sessions"].as_array().map(Vec::len)).unwrap_or(0),
        Err(_) => 0,
    }
}

impl Catalog {
    fn from_document(document: &db::Document) -> Result<Self> {
        const DAMAGED: &str = "Could not read the native conversation catalog";
        let mut head: serde_json::Map<String, serde_json::Value> = serde_json::from_str(&document.body).context(DAMAGED)?;
        for (field, kind) in [("projects", "project"), ("sessions", "session")] {
            let records = document.records.iter().filter(|(of, ..)| of == kind)
                .map(|(.., body)| serde_json::from_str(body)).collect::<serde_json::Result<Vec<serde_json::Value>>>().context(DAMAGED)?;
            head.insert(field.into(), records.into());
        }
        serde_json::from_value(head.into()).context(DAMAGED)
    }

    /// Projects and chats as records, and the rest as one small document.
    fn to_document(&self) -> Result<db::Document> {
        let mut head = serde_json::to_value(self)?;
        let fields = head.as_object_mut().context("Invalid catalog")?;
        fields.remove("projects");
        fields.remove("sessions");
        let mut records = Vec::new();
        for project in &self.projects {
            records.push(("project".to_owned(), project.id.clone(), serde_json::to_string(project)?));
        }
        for session in &self.sessions {
            records.push(("session".to_owned(), session.id.clone(), serde_json::to_string(session)?));
        }
        Ok(db::Document { body: head.to_string(), records })
    }
}

/// Seed `folders` for projects stored before folders existed: the stored
/// single `path` becomes the primary folder, and `path` is re-synced to the
/// primary folder. Idempotent; runs on every catalog load.
fn migrate_project_folders(catalog: &mut Catalog) {
    for project in &mut catalog.projects {
        migrate_project(project);
    }
}

fn migrate_project(project: &mut Project) {
    if project.folders.is_empty() {
        project.folders.push(ProjectFolder {
            path: project.path.clone(),
            label: None,
            is_primary: true,
            added_at: None,
        });
    }
    if !project.folders.iter().any(|folder| folder.is_primary) {
        project.folders[0].is_primary = true;
    }
    project.path = project.primary_path();
}

fn validate_version(version: u32) -> Result<()> {
    ensure!(version == 1, "Unsupported native catalog format {version}");
    Ok(())
}

fn validate_projects(projects: &[Project]) -> Result<()> {
    let mut ids = HashSet::new();
    for project in projects {
        ensure!(
            safe_id(&project.id) && ids.insert(&project.id),
            "Invalid or duplicate workspace identifier in catalog"
        );
        ensure!(
            project.path.is_absolute(),
            "Workspace paths in the catalog must be absolute"
        );
        let mut folder_paths = HashSet::new();
        let mut primaries = 0;
        for folder in &project.folders {
            ensure!(
                folder.path.is_absolute() && folder_paths.insert(&folder.path),
                "Project folder paths in the catalog must be absolute and unique per project"
            );
            if folder.is_primary {
                primaries += 1;
            }
        }
        ensure!(
            primaries <= 1,
            "A project catalog entry may have at most one primary folder"
        );
    }
    Ok(())
}

fn validate_catalog(catalog: &Catalog) -> Result<()> {
    validate_version(catalog.version)?;
    validate_projects(&catalog.projects)?;
    let mut roots = HashSet::new();
    for repo in &catalog.discovered_repos {
        ensure!(
            repo.root.is_absolute() && roots.insert(&repo.root),
            "Discovered repo roots in the catalog must be absolute and unique"
        );
    }
    let mut ids = HashSet::new();
    for session in &catalog.sessions {
        ensure!(
            safe_id(&session.id) && ids.insert(&session.id),
            "Invalid or duplicate conversation identifier in catalog"
        );
        if let Some(id) = session.project_id.as_deref() {
            ensure_project(catalog, id)?;
        }
    }
    if let Some(id) = catalog.selected_project.as_deref() {
        ensure_project(catalog, id)?;
    }
    if let Some(id) = catalog.active_session.as_deref() {
        find_session(catalog, id)?;
    }
    let mut pinned_ids = HashSet::new();
    for id in &catalog.pinned_order {
        ensure!(
            pinned_ids.insert(id) && find_session(catalog, id)?.pinned,
            "Invalid or duplicate pin order in the conversation catalog"
        );
    }
    Ok(())
}

fn project_name(name: &str) -> Result<&str> {
    let name = name.trim();
    ensure!(
        !name.is_empty() && name.chars().count() <= 200 && !name.chars().any(char::is_control),
        "Project names must contain 1–200 printable characters"
    );
    Ok(name)
}

/// Select a project (or none) and open its most recent chat.
fn select_in(catalog: &mut Catalog, id: Option<&str>) {
    catalog.selected_project = id.map(str::to_owned);
    catalog.active_session = catalog
        .sessions
        .iter()
        // Bot chats are not in the session list, so one must not become the open chat.
        .filter(|session| !session.archived && session.bot.is_none() && session.project_id.as_deref() == id)
        .max_by(|a, b| a.updated_at.cmp(&b.updated_at))
        .map(|session| session.id.clone());
}

fn safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
}
const MAX_BRANCHES_PER_PARENT: usize = 32;

fn ensure_branch_capacity(catalog: &Catalog, parent_id: &str) -> Result<()> {
    let children = catalog
        .sessions
        .iter()
        .filter(|record| {
            record.parent_id.as_deref() == Some(parent_id)
                || record
                    .branched_from
                    .as_ref()
                    .is_some_and(|origin| origin.session == parent_id)
        })
        .count();
    ensure!(
        children < MAX_BRANCHES_PER_PARENT,
        "This conversation already has the maximum number of branches ({MAX_BRANCHES_PER_PARENT})"
    );
    Ok(())
}
fn ensure_project<'a>(catalog: &'a Catalog, id: &str) -> Result<&'a Project> {
    catalog
        .projects
        .iter()
        .find(|project| project.id == id)
        .context("Workspace does not exist in this library")
}
fn find_session<'a>(catalog: &'a Catalog, id: &str) -> Result<&'a SessionRecord> {
    match catalog.sessions.iter().find(|session| session.id == id) {
        Some(session) => Ok(session),
        None => Err(missing_session(catalog, id)),
    }
}
fn find_session_mut<'a>(catalog: &'a mut Catalog, id: &str) -> Result<&'a mut SessionRecord> {
    let error = missing_session(catalog, id);
    catalog.sessions.iter_mut().find(|session| session.id == id).ok_or(error)
}
fn missing_session(catalog: &Catalog, id: &str) -> anyhow::Error {
    if catalog.unavailable.iter().any(|(_, record)| record.id == id) {
        anyhow::anyhow!("This conversation's folder is missing or damaged")
    } else {
        anyhow::anyhow!("Conversation does not exist in this library")
    }
}
/// The next title in `base`'s lineage ("my session" -> "my session #2"),
/// mirroring upstream `next_title_in_lineage`: strip any " #N" suffix, then
/// increment the highest existing number (the unnumbered original counts as #1).
fn next_lineage_title(catalog: &Catalog, base: &str) -> Result<String> {
    fn numbered(title: &str) -> (String, Option<u64>) {
        match title.rsplit_once(" #") {
            Some((head, digits))
                if !digits.is_empty()
                    && digits.bytes().all(|byte| byte.is_ascii_digit()) =>
            {
                (head.to_owned(), digits.parse().ok())
            }
            _ => (title.to_owned(), None),
        }
    }
    let (root, _) = numbered(base);
    let mut highest: Option<u64> = None;
    for session in &catalog.sessions {
        let (title_root, number) = numbered(&session.title);
        if title_root == root {
            highest = Some(highest.unwrap_or(1).max(number.unwrap_or(1)));
        }
    }
    match highest {
        Some(highest) => {
            let next = highest.checked_add(1).context("Choose a title for this branch")?;
            Ok(format!("{root} #{next}"))
        }
        None => Ok(root),
    }
}
fn normalize_title(title: &str) -> String {
    title
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(200)
        .collect()
}
fn title_from_history(history: &History) -> Option<String> {
    history
        .turns
        .iter()
        .map(|turn| normalize_title(&turn.prompt))
        .find(|title| !title.is_empty())
        .map(|title| title.chars().take(80).collect())
}
fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true)
}
fn new_id(prefix: &str) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!(
        "{prefix}-{nanos:x}-{:x}-{:x}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

pub(crate) fn atomic_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let parent = path.parent().context("Missing parent directory")?;
    let mut file = NamedTempFile::new_in(parent)?;
    serde_json::to_writer_pretty(&mut file, value)?;
    file.write_all(b"\n")?;
    file.as_file().sync_all()?;
    file.persist(path)
        .with_context(|| format!("Could not replace {}", path.display()))?;
    #[cfg(unix)]
    File::open(parent)?.sync_all()?;
    Ok(())
}

/// Test-only counters for the catalog path a follow-up turn takes.
#[cfg(test)]
pub(crate) mod catalog_probe {
    use std::cell::Cell;
    thread_local! {
        pub(crate) static RECORD_LOADS: Cell<usize> = const { Cell::new(0) };
        pub(crate) static DIRECTORY_CHECKS: Cell<usize> = const { Cell::new(0) };
        pub(crate) static DB_OPENS: Cell<usize> = const { Cell::new(0) };
        pub(crate) static ROWS_SAVED: Cell<usize> = const { Cell::new(0) };
    }
    pub(crate) fn bump(counter: &'static std::thread::LocalKey<Cell<usize>>) {
        counter.with(|value| value.set(value.get() + 1));
    }
    pub(crate) fn reset() {
        RECORD_LOADS.with(|c| c.set(0));
        DIRECTORY_CHECKS.with(|c| c.set(0));
        DB_OPENS.with(|c| c.set(0));
        ROWS_SAVED.with(|c| c.set(0));
    }
}

#[cfg(test)]
mod tests;
