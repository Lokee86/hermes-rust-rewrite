//! Profiles (app/profiles): each one is its own Mercury — own keys, memory,
//! sessions and settings — living at `<root>/profiles/<name>`. The default
//! profile is the library root itself. Bots are profiles too (Bot Mode), so
//! they are listed, but renamed and deleted from the Bots page.
use crate::Library;
use anyhow::{Context, Result, bail, ensure};
use mercury_engine::db::LIVE_DATABASE_FILES;
use mercury_engine::profile_home::{DELETE_RECORD_PREFIX, is_named_home, lock_named_registries, lock_registry};
use std::{fs, io::Write, path::{Path, PathBuf}, process::Command};

mod archive;
mod backup_archive;
mod backup_identity;
pub(crate) use backup_identity::open_backup_directory;
#[cfg(test)]
mod delete_tests;
#[cfg(test)]
mod pending_tests;
#[cfg(test)]
mod projection_tests;

#[derive(Clone, Debug, PartialEq)]
pub struct Profile { pub name: String, pub path: PathBuf, pub is_default: bool, pub is_bot: bool, pub delete_incomplete: bool, pub model: String, pub skill_count: usize, pub sessions: usize }

pub fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && name.bytes().next().is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_') && name != "default"
}

pub fn name_for_home(home: &Path) -> &str {
    home.parent()
        .filter(|parent| parent.file_name().is_some_and(|name| name == "profiles"))
        .and_then(|_| home.file_name()?.to_str())
        .unwrap_or("default")
}

/// The registry root owning a named profile folder (`<root>/profiles/<name>`), when this folder is one.
pub(crate) fn named_registry(home: &Path) -> Option<PathBuf> {
    let parent = home.parent()?;
    if !parent.file_name().is_some_and(|name| name == "profiles") { return None }
    parent.parent().map(Path::to_owned)
}

fn is_migration_store(name: &std::ffi::OsStr) -> bool {
    name.eq_ignore_ascii_case("backend_migration") || name.eq_ignore_ascii_case("backend_migration.json")
}

fn omit_profile_archive_member(member: &Path) -> bool {
    // Managed enrollment and pending desktop actions belong to this installation.
    member == Path::new("plugin-data/reliquary-storage.json")
        || archive::device_entry(member)
        || (member.parent() == Some(Path::new("")) && member.file_name().is_some_and(|leaf| {
            // Leave out exact installed names even if an optional companion appeared
            // after capturing the protected identities. Do not fold user filenames.
            is_migration_store(leaf) || LIVE_DATABASE_FILES.iter().any(|name| leaf == *name)
        }))
}

fn map_profile_create_error(error: std::io::Error) -> anyhow::Error {
    if error.kind() == std::io::ErrorKind::AlreadyExists {
        anyhow::anyhow!("A profile with that name already exists")
    } else {
        error.into()
    }
}

fn describe(name: &str, path: &Path, is_default: bool, is_bot: bool) -> Profile {
    let prefs: serde_json::Value = fs::read(path.join("desktop-preferences.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let skill_count = mercury_engine::skill_catalog::status(path).map(|s| s.installed.difference(&s.disabled).count()).unwrap_or(0);
    let sessions = crate::session_count(path);
    // A deletion that did not finish is shown as the profile it still is on disk, marked: its
    // remaining files are here, and treating it as a normal profile would start it back up.
    let delete_incomplete = !is_default && named_registry(path).is_some_and(|registry| delete_incomplete_in(&registry, name));
    Profile { name: name.into(), path: path.into(), is_default, is_bot, delete_incomplete, model: prefs["model"].as_str().unwrap_or_default().into(), skill_count, sessions }
}

/// A profile's chat database inside its archive.
const EXPORTED_DATABASE: &str = "mercury-export.db";
/// `_APPLICATION_ID` and `_SCHEMA_VERSION` of the projection in python-host's compat.py.
const PROJECTION_APPLICATION_ID: i64 = 0x4852_5048;
const PROJECTION_VERSION: i64 = 1;
/// A rename records where the profile is going in the registry root before the folder moves and
/// removes the record once the projection is bound. The record is what identifies a moved
/// profile after another profile takes its old name.
const RENAME_RECORD: &str = "profile-rename.json";

/// Locate the registry of a canonical profile home without opening either directory.
pub fn registry_root(home: &Path) -> Result<&Path> {
    if name_for_home(home) == "default" {
        return Ok(home);
    }
    home.parent().and_then(Path::parent).context("A profile folder has no registry")
}

impl mercury_engine::profile_home::ProfileTarget for Library {
    fn lock_for_write(&self) -> Result<mercury_engine::profile_home::ProfileWrite<'_>> {
        if is_named_home(registry_root(self.root())?) {
            return mercury_engine::profile_home::ProfileWrite::named(self.root(), self.identity());
        }
        let registry = lock_registry(registry_root(self.root())?)?;
        Self::refuse_incomplete_deletion(self.root())?;
        mercury_engine::profile_home::ProfileWrite::locked(self.root(), self.identity(), registry)
    }
}

impl Library {
    /// The library that holds every profile. A named profile's home is `<root>/profiles/<name>`;
    /// its own folder holds no other profiles, so listing or creating them there would make a
    /// nested registry.
    pub fn registry(&self) -> Result<Library> {
        let root = registry_root(self.root())?;
        if root == self.root() {
            return Ok(self.clone());
        }
        Library::open(root)
    }
    fn profiles_dir(&self) -> PathBuf { self.root().join("profiles") }
    /// A named library owns its children but is itself subject to rename or replacement.
    fn lock_soul(&self, name: &str) -> Result<Vec<fs::File>> {
        if name == "default" && is_named_home(self.root()) {
            return lock_named_registries(self.root(), self.identity());
        }
        self.lock_profiles()
    }
    pub(crate) fn lock_profiles(&self) -> Result<Vec<fs::File>> {
        let mut locks = lock_named_registries(self.root(), self.identity())?;
        locks.push(lock_registry(self.root())?);
        Ok(locks)
    }
    pub(crate) fn ensure_profiles_dir(&self) -> Result<PathBuf> {
        let path = self.profiles_dir();
        fs::create_dir_all(&path)?;
        ensure!(fs::symlink_metadata(&path)?.file_type().is_dir(), "Profiles must be stored in a regular directory");
        Ok(path)
    }
    pub fn profiles(&self) -> Result<Vec<Profile>> {
        let bots: Vec<String> = self.bots().unwrap_or_default().into_iter().map(|b| b.name).collect();
        let mut out = vec![describe("default", self.root(), true, false)];
        let mut named: Vec<String> = vec![];
        if let Ok(entries) = fs::read_dir(self.profiles_dir()) {
            named.extend(entries.flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).filter_map(|e| e.file_name().into_string().ok()).filter(|n| valid_name(n)));
        }
        // A deletion whose removal landed but whose record never finished leaves no directory to
        // list. Its incomplete record still names the unfinished deletion, so the profile is listed
        // (marked delete incomplete) until the operator finishes it: without this entry no surface
        // offers the finish, and the name reads as simply gone while create still refuses it.
        if let Ok(entries) = fs::read_dir(self.root()) {
            for entry in entries.flatten() {
                let file = entry.file_name();
                let Some(name) = file.to_str().and_then(|text| text.strip_prefix(DELETE_RECORD_PREFIX)).filter(|name| valid_name(name) && !named.iter().any(|existing| existing.as_str() == *name)) else { continue };
                if delete_incomplete_in(self.root(), name) { named.push(name.to_owned()); }
            }
        }
        named.sort();
        for name in named { let is_bot = bots.contains(&name); out.push(describe(&name, &self.profiles_dir().join(&name), false, is_bot)); }
        Ok(out)
    }

    /// Describe the profile that owns this library without opening its registry.
    pub fn current_profile(&self) -> Profile {
        let name = name_for_home(self.root());
        describe(name, self.root(), name == "default", false)
    }

    pub fn profile_path(&self, name: &str) -> Result<PathBuf> {
        if name == "default" { return Ok(self.root().to_owned()); }
        ensure!(valid_name(name), "Lowercase letters, digits, hyphens and underscores. Must start with a letter or digit.");
        Ok(self.profiles_dir().join(name))
    }
    pub fn create_profile(&self, name: &str) -> Result<Profile> {
        self.create_profile_with_soul(name, None)
    }
    pub fn create_profile_with_soul(&self, name: &str, soul: Option<&str>) -> Result<Profile> {
        let _lock = self.lock_profiles()?;
        // A rename stopped before it bound its projection is finished before its old name is handed
        // to a new profile, or nothing would identify the profile that moved away.
        self.finish_pending_rename(|record| record.from == name)?;
        let path = self.profile_path(name)?;
        match read_delete_state(self.root(), name) {
            // A deletion that did not finish keeps its remaining files: the name is not handed to a
            // new profile over them. Finish the deletion first; creating the name is then deliberate.
            Some(DeleteState::Incomplete) => bail!("Deleting {name} did not finish and its remaining files are preserved; finish the deletion (delete {name} again) before creating a profile with this name"),
            Some(DeleteState::Finished) => {
                clear_delete_record(self.root(), name)?;
                // Only an empty shell a stale writer remade can be proved to hold none of the deleted
                // profile's data, so only that is removed here. A directory with anything in it is not
                // removed: it may be a replacement profile that claimed the freed name while this
                // record lingered, and deleting it would destroy that profile. Refuse instead.
                if path.is_dir() {
                    ensure!(fs::read_dir(&path)?.next().is_none(), "A profile with that name already exists");
                    fs::remove_dir(&path)?;
                } else if path.exists() {
                    bail!("A profile with that name already exists");
                }
            }
            None => {}
        }
        ensure!(!self.bots()?.iter().any(|bot| bot.name == name), "A bot with that name already exists");
        ensure!(name != "default", "A profile with that name already exists");
        self.ensure_profiles_dir()?;
        fs::create_dir(&path).map_err(map_profile_create_error)?;
        // A profile created under a name a deleted one used is a new profile: its id is what tells a
        // stale editor's save apart from this one's.
        let initialized = mercury_engine::profile_home::write_identity(&path)
            .and_then(|_| soul.map_or(Ok(()), |text| write_soul(&path, text)));
        if let Err(error) = initialized {
            let _ = fs::remove_file(path.join(mercury_engine::profile_home::IDENTITY_FILE));
            let _ = fs::remove_dir(&path);
            return Err(error);
        }
        Ok(describe(name, &path, false, false))
    }
    pub fn rename_profile(&self, from: &str, to: &str) -> Result<()> {
        let _lock = self.lock_profiles()?;
        self.finish_pending_rename(|_| true)?;
        ensure!(from != "default", "The default profile can't be renamed");
        ensure!(!self.bots()?.iter().any(|b| b.name == from), "Rename bots from the Bots page");
        let (a, b) = (self.profile_path(from)?, self.profile_path(to)?);
        ensure!(a.is_dir(), "No such profile");
        ensure!(!b.exists(), "A profile with that name already exists");
        // A profile whose deletion did not finish is not renamed into a fresh start, and a name
        // recorded incomplete is not handed to a rename either: neither move may launder the
        // preserved leftovers into a normal profile, and a refused rename leaves the record as it is.
        ensure!(!delete_incomplete_in(self.root(), from), "Deleting {from} did not finish; finish the deletion before renaming it");
        ensure!(!delete_incomplete_in(self.root(), to), "Deleting {to} did not finish; finish that deletion before reusing its name");
        // A finished deletion's record does not survive either name being published over: the profile
        // moving here, or away from a name a finished delete left behind, owns its name now, and a
        // lingering finished record would let a later create read that profile as the old shell.
        for published in [from, to] {
            if read_delete_state(self.root(), published) == Some(DeleteState::Finished) { clear_delete_record(self.root(), published)?; }
        }
        // The record goes down before the move and the binding finishes after it: everything before
        // the move is undone, everything after it is finished.
        let projection = self.record_rename(from, to)?;
        if let Err(error) = fs::rename(&a, &b) {
            // The move never happened, so the record has nothing to finish.
            if projection { let _ = clear_rename_record(self.root()); }
            return Err(error.into());
        }
        self.bind_rename(to, projection)
    }

    /// Read the projection and record where the profile is going, before its folder moves. The move
    /// stays the commit point; the record is what lets a later open identify the moved profile even
    /// when its old name has been given to a new one in the meantime. Returns whether the projection
    /// has to be bound after the move.
    fn record_rename(&self, from: &str, to: &str) -> Result<bool> {
        // The projection is read, never written, here: one this app cannot bind refuses the rename
        // while the profile is still where it is.
        let projection = projection_owner(&self.profile_path(from)?)?.is_some();
        if projection { write_rename_record(self.root(), from, to)?; }
        Ok(projection)
    }

    /// Bind the moved profile's projection to the folder that exists, then drop the record.
    fn bind_rename(&self, to: &str, projection: bool) -> Result<()> {
        if !projection { return Ok(()) }
        bind_projection(&self.profile_path(to)?).context("Profile renamed, but its memory session projection could not be bound; reopening the profile finishes it")?;
        let _ = clear_rename_record(self.root());
        Ok(())
    }

    /// Finish a rename this registry recorded and then stopped, and bind a projection left naming a
    /// folder this store no longer has. A rename binds the projection after it moves the folder, so
    /// a process that stops in between leaves the old name behind and the memory host then refuses
    /// the profile. The record names the destination, so the old name being reused cannot hide it.
    /// What the record does not explain is repaired only where the repair is narrow: this app's
    /// projection, a name inside this profile store, and nothing at the recorded name, so a profile
    /// copied from another installation stays as it is for the host to refuse. Repeating either
    /// step does nothing.
    ///
    /// `held` is the registry lock when the caller already holds it: an export opens the profile it
    /// is archiving, and must not wait for a lock it owns. Otherwise the recovery takes the lock and
    /// keeps it across the read, the binding and the cleanup, because a record read without it can be
    /// out of date by the time it is cleared: a locked mutation finishes that repair and records a
    /// newer rename, and removing the record "the one that was read" would delete the newer one.
    pub(crate) fn recover_projection_binding(&self, held: Option<&fs::File>) -> Result<()> {
        if name_for_home(self.root()) == "default" { return Ok(()) }
        let Some(registry) = self.root().parent().and_then(Path::parent) else { return Ok(()) };
        // An open usually has nothing to repair, and taking the registry lock on every profile open
        // would serialize opens behind a running export. This look is read-only; the decision below
        // is made again under the lock, against the record the registry holds then.
        if !self.repair_pending(registry) { return Ok(()) }
        let _lock = match held { Some(_) => None, None => Some(lock_registry(registry)?) };
        // The record sits in the registry root, one level above `profiles/`.
        finish_recorded_rename(registry, |record| record.to == name_for_home(self.root()))?;
        self.repair_stale_projection()
    }

    /// Whether opening this profile has anything to decide at all: a rename record this store holds,
    /// or a projection that names a folder other than this one.
    pub(crate) fn repair_pending(&self, registry: &Path) -> bool {
        if fs::symlink_metadata(rename_record_path(registry)).is_ok() { return true }
        // A file this app cannot read names no folder it may bind, so it is not a reason to take the
        // lock: the pass under it reports the file, and the open goes on either way.
        projection_owner(self.root()).is_ok_and(|owner| owner.is_some_and(|owner| ordinary(Path::new(&owner)) != ordinary(self.root())))
    }

    /// The repair that needs no record: this app's projection, a name inside this profile store, and
    /// nothing at the name it still records.
    fn repair_stale_projection(&self) -> Result<()> {
        let Some(owner) = projection_owner(self.root())? else { return Ok(()) };
        let (owner, home) = (ordinary(Path::new(&owner)), ordinary(self.root()));
        if owner == home { return Ok(()) }
        let Some(parent) = home.parent() else { return Ok(()) };
        let recorded = owner.parent().and_then(|parent| fs::canonicalize(parent).ok()).map(|parent| ordinary(&parent));
        if recorded.as_deref() != Some(parent) { return Ok(()) }
        if owner.exists() { return Ok(()) }
        bind_projection(self.root())
    }

    /// Finish a rename recorded in this library's registry, when `allowed` accepts it. A profile's own
    /// library records nothing, so only the registry acts.
    fn finish_pending_rename(&self, allowed: impl Fn(&RenameRecord) -> bool) -> Result<()> {
        if name_for_home(self.root()) != "default" { return Ok(()) }
        finish_recorded_rename(self.root(), allowed)
    }
    pub fn profile_path_for_deletion(&self, name: &str) -> Result<PathBuf> {
        ensure!(name != "default", "The default profile can't be deleted");
        ensure!(!self.bots()?.iter().any(|b| b.name == name), "Delete bots from the Bots page");
        let path = self.profile_path(name)?;
        ensure!(path.is_dir(), "No such profile");
        ensure!(
            fs::canonicalize(&path)? == path,
            "The profile directory must be inside the local profile store"
        );
        Ok(path)
    }

    pub fn delete_profile(&self, name: &str) -> Result<()> {
        self.delete_profile_with_cleanup(name, |_| Ok(()))
    }

    /// Whether `name` has a recorded deletion that did not finish. A registry library answers from
    /// its own root; a named profile's library answers from the registry that owns it.
    pub fn profile_delete_incomplete(&self, name: &str) -> bool {
        if name_for_home(self.root()) == "default" { return delete_incomplete_in(self.root(), name); }
        match named_registry(self.root()) {
            Some(registry) => delete_incomplete_in(&registry, name),
            None => delete_incomplete_in(self.root(), name),
        }
    }

    /// Run host cleanup while profile directory mutations are fenced.
    pub fn delete_profile_with_cleanup(&self, name: &str, cleanup: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
        let _lock = self.lock_profiles()?;
        let profile = match self.profile_path_for_deletion(name) {
            Ok(profile) => profile,
            Err(error) => {
                // No folder remains to remove. Only a recorded deletion may finish here, by clearing
                // its record under the same lock: the removal already landed, or the record outlived
                // it. A missing profile with no record keeps the refusal it had.
                let absent = self.profile_path(name).is_ok_and(|path| !path.exists());
                if !absent || read_delete_state(self.root(), name).is_none() { return Err(error); }
                clear_delete_record(self.root(), name)?;
                return Ok(());
            }
        };
        // The incomplete record goes down before any destructive step, so a cleanup or removal that
        // refuses — or a process that stops — leaves a profile the registry can name as unfinished
        // instead of a partial folder that opens as if nothing happened. Deleting the name again is
        // the finish operation: it re-runs this same path under this same lock.
        write_delete_state(self.root(), name, DeleteState::Incomplete)?;
        cleanup(&profile).with_context(|| format!("Deleting {name} did not finish; its remaining files are preserved. Delete {name} again to finish the deletion"))?;
        mercury_engine::plugins::remove_dir(&profile).with_context(|| format!("Deleting {name} did not finish; its remaining files are preserved. Delete {name} again to finish the deletion"))?;
        // The record is rewritten as finished before it is cleared, under the lock this whole delete
        // holds, so a stop in between leaves a finished record behind — which creating the name
        // clears — instead of an incomplete one over files that are already gone. A rewrite that
        // fails leaves the record unreadable-as-finished, so the name stays refused until the
        // deletion is finished by deleting it again.
        write_delete_state(self.root(), name, DeleteState::Finished)
            .with_context(|| format!("Profile {name} was removed, but its deletion could not be recorded as finished. If {name} later shows as delete incomplete, finish it by deleting {name} again"))?;
        clear_delete_record(self.root(), name)
            .with_context(|| format!("Deleting {name} finished, but its record could not be removed. Delete {name} again to clear it"))?;
        Ok(())
    }
    /// Read the editor's contents and identity together under the same lock as profile mutations.
    pub fn profile_soul_snapshot(&self, name: &str) -> Result<(String, Option<String>)> {
        let _lock = self.lock_soul(name)?;
        let path = self.profile_path(name)?;
        Library::refuse_incomplete_deletion(&path)?;
        let identity = named_home_identity(&path)?;
        let file = path.join("SOUL.md");
        let soul = match fs::read_to_string(&file) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(error).with_context(|| format!("Could not read {}", file.display())),
        };
        Ok((soul, identity))
    }
    pub fn profile_soul(&self, name: &str) -> Result<String> {
        self.profile_soul_snapshot(name).map(|(text, _)| text)
    }
    /// Save a profile's SOUL.md. `expected` is the id the editor read when it opened the profile, or
    /// `None` for a caller that read nothing; either way a home that no longer exists is refused,
    /// and the whole decision runs under the profile mutation lock so a delete cannot land between
    /// the check and the write.
    pub fn set_profile_soul(&self, name: &str, text: &str, expected: Option<&str>) -> Result<()> {
        let path = self.profile_path(name)?;
        let _lock = self.lock_soul(name)?;
        Library::refuse_incomplete_deletion(&path)?;
        mercury_engine::profile_home::ensure_live(&path, expected)?;
        write_soul(&path, text)
    }
    /// Run a local edit on the profile this handle opened. Do not make network
    /// requests or call another registry operation while this guard is held.
    pub fn with_profile_write<T>(&self, edit: impl FnOnce(&Path) -> Result<T>) -> Result<T> {
        use mercury_engine::profile_home::ProfileTarget;
        let _write = self.lock_for_write()?;
        edit(self.root())
    }
    /// Save plugin settings in this library's profile.
    pub fn set_plugin_config(&self, name: &str, values: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
        self.with_profile_write(|root| mercury_engine::plugins::set_config(root, name, values, self.identity()))
    }
    /// Merge a gateway settings patch into the profile that received the request.
    pub fn merge_plugin_config(&self, name: &str, values: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
        self.with_profile_write(|root| mercury_engine::plugins::merge_config(root, name, values, self.identity()))
    }
    /// Save a validated desktop form for the profile this library opened.
    pub fn save_plugin_config_form(
        &self,
        name: &str,
        inputs: &std::collections::BTreeMap<String, String>,
        cleared_secrets: &std::collections::BTreeSet<String>,
    ) -> Result<()> {
        self.with_profile_write(|root| mercury_engine::plugins::save_config_form(root, name, inputs, cleared_secrets, self.identity()))
    }
    /// A `.tar.gz` of one named profile (its sessions, memory, settings, keys).
    pub fn export_profile(&self, name: &str, dest: &Path) -> Result<()> {
        ensure!(name != "default", "Back up the default profile from Settings › Backup");
        // Exports share one database copy inside the profile: another export could remove it while
        // this one archives it, leaving an archive with no chats that still reports success.
        let locks = self.lock_profiles()?;
        let profile = self.profile_path(name)?;
        ensure!(profile.is_dir(), "No such profile");
        // The database and its companions may change while tar reads them, so a copy goes instead.
        let copy = profile.join(EXPORTED_DATABASE);
        // The profile's catalog stays locked from the snapshot until tar has read every chat
        // folder: a chat deleted in between would leave a catalog entry with no folder, which the
        // restored profile refuses to open.
        let archive = Library::open_holding(&profile, locks.last())?.holding_catalog(|| {
            let _copy = archive::snapshot(&profile, &copy)?;
            let protected = [LIVE_DATABASE_FILES.as_slice(), archive::RESTART_FILES.as_slice()].concat();
            backup_archive::write(&profile, name, dest, &protected, omit_profile_archive_member)
        })?;
        archive.persist(dest).context("Could not write the profile archive")?;
        Ok(())
    }
    /// Import an archive made by `export_profile`; returns the profile's name.
    pub fn import_profile(&self, archive: &Path) -> Result<String> {
        let _lock = self.lock_profiles()?;
        self.finish_pending_rename(|_| true)?;
        // Everything that can fail runs in staging; the move publishes a profile already bound to the
        // folder it will occupy.
        let (staging, name) = self.stage_import(archive)?;
        fs::rename(staging.path().join(&name), self.profiles_dir().join(&name)).context("Could not add the imported profile")?;
        Ok(name)
    }

    /// Unpack an archive beside the profiles, validate it and bind its projection to the name it will
    /// be published under. The caller publishes it with one move; dropping the staging directory
    /// instead leaves no profile behind.
    fn stage_import(&self, archive: &Path) -> Result<(tempfile::TempDir, String)> {
        let listing = Command::new("tar").arg("-tzf").arg(archive).output().context("tar is not available")?;
        ensure!(listing.status.success(), "That file is not a profile archive");
        let entries = String::from_utf8_lossy(&listing.stdout).into_owned();
        let mut tops = entries.lines().filter_map(|l| l.trim_start_matches("./").split('/').next()).filter(|t| !t.is_empty()).collect::<Vec<_>>();
        tops.sort(); tops.dedup();
        let [name] = tops.as_slice() else { bail!("A profile archive holds exactly one profile folder") };
        ensure!(valid_name(name), "The archive's profile name is not valid");
        ensure!(!entries.lines().any(|l| l.starts_with('/') || l.split('/').any(|p| p == "..")), "The archive has unsafe paths");
        // Hard links are checked from the listing, which every platform's tar can report: Windows
        // offers no stable link count to check after unpacking.
        let verbose = Command::new("tar").arg("-tvzf").arg(archive).output().context("tar is not available")?;
        ensure!(verbose.status.success(), "That file is not a profile archive");
        // A hard link inside the profile (a package cache, say) is safe once unpacked as a copy of
        // its own; one naming anything outside the profile folder is refused.
        // Only a hard-link entry (its mode starts with `h`) names a target. Its own name may also
        // contain " link to ", so every reading of the line must keep the target inside.
        let inside = |target: &str| target.trim_start_matches("./").strip_prefix(&format!("{name}/")).is_some_and(|rest| !rest.split('/').any(|part| part == ".."));
        let listing = String::from_utf8_lossy(&verbose.stdout);
        ensure!(listing.lines().filter(|line| line.starts_with('h'))
            .all(|line| line.match_indices(" link to ").all(|(at, separator)| inside(line[at + separator.len()..].trim()))),
            "The archive holds a hard link to a file outside its profile");
        ensure!(read_delete_state(self.root(), name) != Some(DeleteState::Incomplete), "Deleting {name} did not finish and its remaining files are preserved; finish that deletion before importing under this name");
        ensure!(!self.profiles_dir().join(name).exists(), "A profile named {name} already exists");
        ensure!(!self.bots()?.iter().any(|bot| bot.name == *name), "A bot with that name already exists");
        // Publishing under this name retires a finished deletion's record with it (as rename does):
        // the imported profile owns the name now, and the record must not outlive it into a later create.
        if read_delete_state(self.root(), name) == Some(DeleteState::Finished) { clear_delete_record(self.root(), name)?; }
        self.ensure_profiles_dir()?;
        // Unpacked beside the profiles first: a link in the archive would let the profile read,
        // chmod or overwrite a file outside it, so nothing appears until the whole tree passes.
        // The staging name is not a valid profile name, so the profile list never shows it.
        let staging = tempfile::Builder::new().prefix(".import-").tempdir_in(self.profiles_dir())?;
        // The managed store is installation-local. An archive restores the profile, which enrolls anew.
        let status = Command::new("tar").arg(format!("--exclude={name}/plugin-data/reliquary-storage.json")).arg("-xzf").arg(archive).arg("-C").arg(staging.path()).status()?;
        ensure!(status.success(), "Could not unpack the profile archive");
        let unpacked = staging.path().join(name);
        ensure!(fs::symlink_metadata(&unpacked)?.is_dir(), "A profile archive holds one profile folder, not a file");
        // An export keeps workspace links such as npm's executable links. Followed, one could reach
        // outside the profile, so they are left out; npm recreates them.
        drop_links(&unpacked)?;
        archive::remove_device_state(&unpacked, true)?;
        separate_hard_links(&unpacked)?;
        ensure!(only_folders_and_files(&unpacked)?, "The archive holds links, which a profile archive never does");
        // Invalidate old writers for this profile and every nested home.
        mercury_engine::profile_home::write_identity(&unpacked)?;
        archive::renew_nested_identities(&unpacked)?;
        // The profile is finished in staging, so a failure leaves no half-imported profile blocking
        // a retry under the same name.
        let copy = unpacked.join(EXPORTED_DATABASE);
        if copy.try_exists()? {
            ensure!(copy.is_file(), "Invalid profile database snapshot");
            // A live database or its journal could overwrite the exported chats on first open.
            for file in LIVE_DATABASE_FILES.iter().filter(|file| !file.ends_with(".setup")) {
                ensure!(!unpacked.join(file).try_exists()?, "Profile archive mixes a database snapshot and live database files");
            }
            let database = unpacked.join(mercury_engine::db::FILE);
            fs::rename(copy, &database)?;
            // An archive from an earlier version stored the copy readable by everyone.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&database, fs::Permissions::from_mode(0o600))?;
            }
        }
        archive::restore_workspaces(&unpacked, &self.profiles_dir().join(name))?;
        // The staged copy is bound to the folder it will occupy before that folder is published, so a
        // stop after the move can no longer leave the import naming the registry it came from.
        self.bind_staged_import(&unpacked, name)?;
        Ok((staging, name.to_string()))
    }

    /// Bind an imported profile while it is still in staging: the destination does not exist yet, so
    /// its folder is resolved through this store's profiles directory.
    fn bind_staged_import(&self, unpacked: &Path, name: &str) -> Result<()> {
        if projection_owner(unpacked)?.is_none() { return Ok(()) }
        let home = fs::canonicalize(self.profiles_dir())?.join(name);
        bind_projection_at(unpacked, &home).context("Could not bind the imported profile's memory session projection")
    }
}

/// The Python memory host's session projection (`state.db`) records the profile folder it belongs
/// to and refuses to open anywhere else. Reading it never changes it, so a move can validate the
/// projection first and bind it afterwards. `None` means no file, or one this app did not make:
/// both are left where they are for the host to refuse.
fn projection_owner(profile: &Path) -> Result<Option<String>> {
    let path = profile.join("state.db");
    if !fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_file()) { return Ok(None) }
    // A damaged file is not a projection this app can bind; the host refuses it either way.
    let Ok(db) = rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY) else { return Ok(None) };
    let owned = db.query_row("PRAGMA application_id", [], |row| row.get::<_, i64>(0)).is_ok_and(|id| id == PROJECTION_APPLICATION_ID)
        && db.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0)).is_ok_and(|version| version == PROJECTION_VERSION);
    if !owned { return Ok(None) }
    let owners: Vec<String> = db.prepare("SELECT home FROM projection_owner")
        .and_then(|mut rows| rows.query_map([], |row| row.get(0))?.collect())
        .unwrap_or_default();
    // One row is the host's own invariant; binding a projection that names no single folder would
    // leave it silent about where the profile now lives.
    let [owner] = owners.as_slice() else { bail!("The memory session projection does not name exactly one profile") };
    Ok(Some(owner.clone()))
}

/// Validate the source binding before publishing a staged application root.
pub fn relocate_projection(staged: &Path, old: &Path, new: &Path) -> Result<()> {
    if let Some(owner) = projection_owner(staged)? {
        ensure!(Path::new(&owner) == ordinary(old), "Memory projection belongs to another profile");
        bind_projection_at(staged, new)?;
    }
    Ok(())
}

/// Point an app-owned projection at the folder it occupies now.
fn bind_projection(profile: &Path) -> Result<()> {
    bind_projection_at(profile, &fs::canonicalize(profile)?)
}

/// Point an app-owned projection at `home`. A staged import is bound before it is published, so the
/// folder it names does not exist yet and the caller resolves it.
fn bind_projection_at(profile: &Path, home: &Path) -> Result<()> {
    let home = ordinary(home);
    let db = rusqlite::Connection::open(profile.join("state.db")).context("Could not update the memory session projection")?;
    db.execute("UPDATE projection_owner SET home = ?1", [home.to_string_lossy()]).context("Could not update the memory session projection")?;
    Ok(())
}

/// A rename's destination, recorded before the folder moves so an interrupted one can still be
/// finished after its old name is reused.
#[derive(serde::Serialize, serde::Deserialize)]
struct RenameRecord { from: String, to: String }

fn write_soul(home: &Path, text: &str) -> Result<()> {
    let file = tempfile::NamedTempFile::new_in(home)?;
    fs::write(file.path(), text)?;
    file.persist(home.join("SOUL.md"))?;
    Ok(())
}

/// Hold the registry through named-home initialization and recovery. Export already owns it.
pub(crate) fn lock_named_open(home: &Path, held: Option<&fs::File>) -> Result<Vec<fs::File>> {
    if !is_named_home(home) { return Ok(Vec::new()) }
    let registry = registry_root(home)?;
    if held.is_none() && is_named_home(registry) { return lock_named_registries(home, None) }
    let managed = registry.join("profiles.lock").is_file();
    let mut locks = Vec::new();
    if held.is_none() {
        fs::create_dir_all(registry)?;
        locks.push(lock_registry(registry)?);
    }
    Library::refuse_incomplete_deletion(home)?;
    // Only a standalone first run may create a missing home here.
    ensure!(
        home.is_dir() || (!managed && held.is_none() && !registry.join("profiles").exists()),
        "Profile '{}' no longer exists; create it again or open another profile",
        name_for_home(home)
    );
    Ok(locks)
}

/// The id a profile's home records, minting the first one for a profile that predates identity
/// records. The default profile records none: its home is the registry root, which nothing retires.
pub(crate) fn named_home_identity(home: &Path) -> Result<Option<String>> {
    if !is_named_home(home) { return Ok(None) }
    mercury_engine::profile_home::ensure_identity(home).map(Some)
}

fn rename_record_path(registry: &Path) -> PathBuf { registry.join(RENAME_RECORD) }

fn write_rename_record(registry: &Path, from: &str, to: &str) -> Result<()> {
    // The record only has to be complete before the move. A torn write reads as no record, and at
    // that point the folder has not moved, so there is nothing to finish.
    let body = serde_json::to_vec(&RenameRecord { from: from.into(), to: to.into() })?;
    fs::write(rename_record_path(registry), body).context("Could not record the profile rename")?;
    Ok(())
}

/// Remove the record this pass read and judged, and only that one. A newer mutation replaces the
/// file with a record of its own, so clearing whatever sits at the path would lose the newer rename's
/// recovery; the registry lock keeps a replacement from landing between the read and the removal, and
/// the comparison keeps a caller that holds no lock from removing a record it never judged.
fn clear_judged_rename_record(registry: &Path, record: &RenameRecord) -> Result<()> {
    let Ok(body) = fs::read(rename_record_path(registry)) else { return Ok(()) };
    match serde_json::from_slice::<RenameRecord>(&body) {
        Ok(current) if current.from == record.from && current.to == record.to => clear_rename_record(registry),
        _ => Ok(()),
    }
}

fn clear_rename_record(registry: &Path) -> Result<()> {
    match fs::remove_file(rename_record_path(registry)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

/// A recorded profile deletion: still under way (or interrupted), or one whose removal finished.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DeleteState { Incomplete, Finished }

impl DeleteState {
    fn bytes(self) -> &'static [u8] {
        match self { DeleteState::Incomplete => b"incomplete\n", DeleteState::Finished => b"deleted\n" }
    }
}

/// Only a record that reads as a finished delete lets a name be reused: a retry rewrites the record
/// in place, and a stop between the rewrite and the write leaves an empty or torn record that must
/// keep the leftovers, not read as a shell a create may replace.
pub(crate) fn delete_state_of(bytes: &[u8]) -> DeleteState {
    match std::str::from_utf8(bytes) {
        Ok(text) if text.trim() == "deleted" => DeleteState::Finished,
        _ => DeleteState::Incomplete,
    }
}

fn delete_record_path(registry: &Path, name: &str) -> PathBuf { registry.join(format!("{DELETE_RECORD_PREFIX}{name}")) }

/// A failure to reach a deletion record is either "there is no record" or a record this app could
/// not touch. Reading and clearing share the rule: `NotFound` is the only error that says the
/// record is gone, so a read that sees it reports no recorded deletion and a cleanup may count
/// itself finished; every other error means a record may still be there, so a read preserves the
/// incomplete state and a cleanup fails instead of reporting success over a stale record.
fn delete_record_absent(error: &std::io::Error) -> bool { matches!(error.kind(), std::io::ErrorKind::NotFound) }

/// What a failed read of the record means, in either place it can fail: the lookup and the read
/// itself. A record that disappeared between the two is a record none - a reader must not report an
/// incomplete deletion, or refuse to open the profile, for a cleanup that already cleared it.
fn delete_read_failure(error: &std::io::Error) -> Option<DeleteState> {
    if delete_record_absent(error) { None } else { Some(DeleteState::Incomplete) }
}

/// The recorded deletion state for `name`, or none when no deletion was recorded. A record that
/// cannot be read still counts as incomplete: preserving the files it may guard costs a retry.
pub(crate) fn read_delete_state(registry: &Path, name: &str) -> Option<DeleteState> {
    let path = delete_record_path(registry, name);
    // A record is a regular file this app wrote. A link or special file at its path is not ours to
    // follow: it counts as incomplete, so the files it may guard stay preserved.
    let metadata = match fs::symlink_metadata(&path) { Ok(metadata) => metadata, Err(error) => return delete_read_failure(&error) };
    if !metadata.file_type().is_file() { return Some(DeleteState::Incomplete) }
    match fs::read(&path) {
        Ok(bytes) => Some(delete_state_of(&bytes)),
        Err(error) => delete_read_failure(&error),
    }
}

fn delete_incomplete_in(registry: &Path, name: &str) -> bool { read_delete_state(registry, name) == Some(DeleteState::Incomplete) }

fn write_delete_state(registry: &Path, name: &str, state: DeleteState) -> Result<()> {
    let path = delete_record_path(registry, name);
    let context = || format!("Could not record the deletion state of profile {name}");
    // Publish beside the record and rename over it, as a verified regular file: the rename replaces
    // the path itself, never its target, so a link at the record path cannot redirect the update
    // outside the registry.
    let mut record = tempfile::NamedTempFile::new_in(registry).with_context(context.clone())?;
    record.write_all(state.bytes()).with_context(context.clone())?;
    record.persist(&path).with_context(context)?;
    Ok(())
}

fn clear_delete_record(registry: &Path, name: &str) -> Result<()> {
    // A record that could not be removed is not a record that is gone: propagating that failure is
    // what keeps a delete from reporting a finished cleanup over a stale record. Only `NotFound` -
    // another pass already cleared it - counts as finished.
    match fs::remove_file(delete_record_path(registry, name)) {
        Err(error) if !delete_record_absent(&error) => Err(error.into()),
        _ => Ok(()),
    }
}

/// Finish a rename whose record is still in the registry. The record names the destination, so a
/// destination that exists is the profile that moved there, whatever now sits at the old name; a
/// destination that does not exist means the move never landed and there is nothing to bind.
/// `allowed` decides whether this caller may judge the record at all. Opening a profile has no lock,
/// so it may only finish a record that names it as the destination, and creating a name may only
/// finish one recorded under it; only the locked mutations may finish any record, because a rename
/// in flight has recorded its destination without having moved the folder yet.
fn finish_recorded_rename(registry: &Path, allowed: impl Fn(&RenameRecord) -> bool) -> Result<()> {
    let Ok(body) = fs::read(rename_record_path(registry)) else { return Ok(()) };
    let Ok(record) = serde_json::from_slice::<RenameRecord>(&body) else { return Ok(()) };
    if !valid_name(&record.from) || !valid_name(&record.to) { return clear_rename_record(registry) }
    if !allowed(&record) { return Ok(()) }
    let destination = registry.join("profiles").join(&record.to);
    if destination.is_dir() {
        if let Some(owner) = projection_owner(&destination)? {
            let home = ordinary(&fs::canonicalize(&destination)?);
            if ordinary(Path::new(&owner)) != home { bind_projection_at(&destination, &home)?; }
        }
    }
    clear_judged_rename_record(registry, &record)
}

/// The memory host stores and compares the ordinary drive or UNC path, while Windows canonicalizes to
/// the verbatim `\\?\C:\...` form. No real path on another platform carries the prefix, so the rewrite
/// runs everywhere and one test can pin it on every platform.
fn ordinary(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    let bytes = raw.as_bytes();
    if bytes.len() >= 8 && bytes[..8].eq_ignore_ascii_case(b"\\\\?\\UNC\\") {
        return PathBuf::from(format!("\\\\{}", &raw[8..]));
    }
    if let Some(rest) = raw.strip_prefix("\\\\?\\") {
        let bytes = rest.as_bytes();
        if bytes.len() > 2 && bytes[1] == b':' && bytes[2] == b'\\' { return PathBuf::from(rest) }
    }
    path.to_owned()
}

/// Give every hard-linked file in the tree a copy of its own, so writing one name never changes
/// another. Windows offers no stable link count; there the archive check above is the guard.
fn separate_hard_links(path: &Path) -> Result<()> {
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            separate_hard_links(&entry.path())?;
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if kind.is_file() && entry.metadata()?.nlink() > 1 {
                let copy = tempfile::NamedTempFile::new_in(path)?;
                fs::copy(entry.path(), copy.path())?;
                fs::set_permissions(copy.path(), entry.metadata()?.permissions())?;
                copy.persist(entry.path())?;
            }
        }
    }
    Ok(())
}

/// Remove every symbolic link in the tree without following any.
fn drop_links(path: &Path) -> Result<()> {
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            fs::remove_file(entry.path()).or_else(|_| fs::remove_dir(entry.path()))?;
        } else if kind.is_dir() {
            drop_links(&entry.path())?;
        }
    }
    Ok(())
}

/// Whether the tree holds only folders and files with no other names: a symbolic link, or a file
/// hard-linked to one elsewhere, would reach outside the profile.
fn only_folders_and_files(path: &Path) -> Result<bool> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.is_dir() {
        for entry in fs::read_dir(path)? {
            if !only_folders_and_files(&entry?.path())? {
                return Ok(false);
            }
        }
        return Ok(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() > 1 {
            return Ok(false);
        }
    }
    Ok(metadata.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::projection_tests::{claimed, owned_projection};
    pub(super) fn listed(library: &Library) -> Vec<String> {
        library.profiles().unwrap().into_iter().map(|profile| profile.name).collect()
    }
    #[test]
    fn import_at_the_original_path_leaves_native_memory_ready_for_fresh_enrollment() {
        let root = tempfile::tempdir().unwrap();
        let library = Library::open(root.path()).unwrap();
        let existing = root.path().join("export/work/plugin-data");
        fs::create_dir_all(&existing).unwrap();
        fs::write(existing.join("reliquary-storage.json"), "retired registration").unwrap();
        fs::write(existing.join("preferences.json"), "{}").unwrap();
        let archive = root.path().join("work.tar.gz");
        assert!(Command::new("tar").arg("-czf").arg(&archive).arg("-C").arg(root.path().join("export"))
            .arg("work").status().unwrap().success());
        library.import_profile(&archive).unwrap();
        let data = library.profile_path("work").unwrap().join("plugin-data");
        assert!(!data.join("reliquary-storage.json").exists());
        assert!(data.join("preferences.json").is_file());
    }

    #[test]
    fn an_export_leaves_out_the_native_memory_enrollment() {
        let root = tempfile::tempdir().unwrap();
        let library = Library::open(root.path()).unwrap();
        let data = library.create_profile("work").unwrap().path.join("plugin-data");
        fs::create_dir_all(&data).unwrap();
        fs::write(data.join("reliquary-storage.json"), "installation-local registration").unwrap();
        fs::write(data.join("preferences.json"), "{}").unwrap();
        let archive = root.path().join("work.tar.gz");
        library.export_profile("work", &archive).unwrap();
        let listing = Command::new("tar").arg("-tzf").arg(&archive).output().unwrap();
        let listing = String::from_utf8(listing.stdout).unwrap();
        assert!(listing.lines().any(|path| path == "work/plugin-data/preferences.json"));
        assert!(!listing.lines().any(|path| path == "work/plugin-data/reliquary-storage.json"));
    }

    #[test]
    fn profile_archives_leave_host_migration_files_at_the_source() {
        let source = tempfile::tempdir().unwrap();
        let receiver = tempfile::tempdir().unwrap();
        let library = Library::open(source.path()).unwrap();
        let profile = library.create_profile("work").unwrap().path;
        for directory in ["backend_migration", "project/backend_migration"] {
            fs::create_dir_all(profile.join(directory)).unwrap();
            fs::write(profile.join(directory).join("env.bak"), directory).unwrap();
        }
        fs::write(profile.join("Backend_Migration.JSON"), "source state").unwrap();
        let exported = source.path().join("export.tar.gz");
        library.export_profile("work", &exported).unwrap();
        let output = Command::new("tar").arg("-tzf").arg(&exported).output().unwrap();
        assert!(output.status.success());
        let listing = String::from_utf8(output.stdout).unwrap();
        assert!(!listing.lines().any(|line| line.to_ascii_lowercase().starts_with("work/backend_migration")));
        assert!(!listing.lines().any(|line| line.starts_with(&format!("work/{}", mercury_engine::db::FILE))));
        assert!(listing.lines().any(|line| line == format!("work/{EXPORTED_DATABASE}")));
        assert!(listing.lines().any(|line| line == "work/project/backend_migration/env.bak"));

        let old = source.path().join("old.tar.gz");
        assert!(Command::new("tar").arg("-czf").arg(&old).arg("-C").arg(library.profiles_dir())
            .arg("work").status().unwrap().success());
        let other = Library::open(receiver.path()).unwrap();
        other.import_profile(&old).unwrap();
        let restored = other.profile_path("work").unwrap();
        assert!(!restored.join("backend_migration").exists());
        assert!(!restored.join("Backend_Migration.JSON").exists());
        assert_eq!(fs::read_to_string(restored.join("project/backend_migration/env.bak")).unwrap(),
            "project/backend_migration");
        assert!(profile.join("backend_migration/env.bak").is_file());
    }

    #[test]
    fn default_and_named_profiles_see_the_same_registry_sibling() {
        let root = tempfile::tempdir().unwrap();
        let default = Library::open(root.path().join("owner/library")).unwrap();
        let work = Library::open(default.create_profile("work").unwrap().path).unwrap();
        let sibling = default.create_profile("sibling").unwrap();

        for (caller, library) in [("default", &default), ("work", &work)] {
            let profiles = library.registry().unwrap().profiles().unwrap();
            let observed = profiles.iter().find(|profile| profile.name == sibling.name);
            assert_eq!(
                observed.map(|profile| &profile.path),
                Some(&sibling.path),
                "{caller} should see the owning registry's sibling",
            );
        }
    }

    #[test]
    fn simultaneous_profile_creates_publish_one_profile() {
        let root = tempfile::tempdir().unwrap();
        let first = Library::open(root.path()).unwrap();
        let second = Library::open(root.path()).unwrap();
        let start = std::sync::Barrier::new(2);
        let create = |library: &Library| {
            start.wait();
            library.create_profile("work")
        };

        let (a, b) = std::thread::scope(|scope| {
            let contender = scope.spawn(|| create(&first));
            let result = create(&second);
            (contender.join().unwrap(), result)
        });
        let (profile, conflict) = match (a, b) {
            (Ok(profile), Err(conflict)) | (Err(conflict), Ok(profile)) => (profile, conflict),
            _ => panic!("Exactly one profile creation must succeed"),
        };
        assert_eq!(conflict.to_string(), "A profile with that name already exists");
        assert_eq!(profile.path, first.profile_path("work").unwrap());
        let names: Vec<_> = second.profiles().unwrap().into_iter().map(|profile| profile.name).collect();
        assert_eq!(names, ["default", "work"]);
    }

    #[test]
    fn profile_create_error_mapping_preserves_non_duplicate_filesystem_errors() {
        let duplicate = map_profile_create_error(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "destination already exists",
        ));
        assert_eq!(duplicate.to_string(), "A profile with that name already exists");
        assert_eq!(format!("{duplicate:#}"), "A profile with that name already exists");

        let denied = map_profile_create_error(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "permission denied",
        ));
        assert_ne!(denied.to_string(), "A profile with that name already exists");
        assert!(denied.to_string().contains("permission denied"));
        assert!(format!("{denied:#}").contains("permission denied"));
        assert_eq!(
            denied.downcast_ref::<std::io::Error>().map(std::io::Error::kind),
            Some(std::io::ErrorKind::PermissionDenied),
        );
    }

    #[cfg(unix)]
    #[test]
    fn create_profile_reports_unwritable_profiles_directory_instead_of_duplicate() {
        use std::os::unix::fs::PermissionsExt;

        struct RestorePermissions(PathBuf);
        impl Drop for RestorePermissions {
            fn drop(&mut self) {
                let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
            }
        }

        let root = tempfile::tempdir().unwrap();
        let library = Library::open(root.path()).unwrap();
        let profiles_dir = library.profiles_dir();
        fs::create_dir_all(&profiles_dir).unwrap();
        let _restore = RestorePermissions(profiles_dir.clone());
        fs::set_permissions(&profiles_dir, fs::Permissions::from_mode(0o555)).unwrap();

        let error = library.create_profile("work").unwrap_err();
        assert_ne!(error.to_string(), "A profile with that name already exists");
        assert_ne!(format!("{error:#}"), "A profile with that name already exists");
        assert_eq!(
            error.downcast_ref::<std::io::Error>().map(std::io::Error::kind),
            Some(std::io::ErrorKind::PermissionDenied),
        );
    }

    #[cfg(unix)]
    #[test]
    fn create_profile_reports_already_exists_for_occupied_destination() {
        let root = tempfile::tempdir().unwrap();
        let library = Library::open(root.path()).unwrap();
        let profiles_dir = library.profiles_dir();
        fs::create_dir_all(&profiles_dir).unwrap();
        // A dangling symlink makes `path.exists()` false while `fs::create_dir` fails with AlreadyExists.
        std::os::unix::fs::symlink(root.path().join("missing"), profiles_dir.join("work")).unwrap();
        let error = library.create_profile("work").unwrap_err();
        assert_eq!(error.to_string(), "A profile with that name already exists");
    }

    #[test]
    fn create_rename_soul_export_import_delete() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        assert_eq!(library.profiles().unwrap().len(), 1, "just the default");
        let work = library.create_profile_with_soul("work", Some("Initial persona.")).unwrap();
        assert!(library.create_profile("work").is_err() && library.create_profile("Bad Name").is_err() && library.create_profile("default").is_err());
        let existing_metadata = br#"{"display_name":"Work","id":"user-metadata"}"#;
        fs::write(work.path.join("profile.json"), existing_metadata).unwrap();
        let (soul, identity) = library.profile_soul_snapshot("work").unwrap();
        assert_eq!(soul, "Initial persona.");
        assert!(identity.is_some());
        library.set_profile_soul("work", "You are focused.", identity.as_deref()).unwrap();
        library.rename_profile("work", "office").unwrap();
        assert_eq!(library.profile_soul_snapshot("office").unwrap(), ("You are focused.".into(), identity.clone()));
        let office = Library::open(library.profile_path("office").unwrap()).unwrap();
        assert_eq!(office.identity(), identity.as_deref());
        let chat = office.create_session(None, Some("Exported chat")).unwrap();
        let (_open, _) = mercury_engine::ConversationWriter::open(&chat.directory).unwrap();
        let archive = dir.path().join("office.tar.gz");
        library.export_profile("office", &archive).unwrap();
        drop(_open);
        library.delete_profile("office").unwrap();
        assert_eq!(library.import_profile(&archive).unwrap(), "office");
        let imported = Library::open(library.profile_path("office").unwrap()).unwrap();
        assert_ne!(imported.identity(), identity.as_deref());
        assert_eq!(fs::read(imported.root().join("profile.json")).unwrap().as_slice(), existing_metadata);
        assert_eq!(imported.session(&chat.id).unwrap().title, "Exported chat");
        assert!(!imported.root().join(EXPORTED_DATABASE).exists());
        assert!(library.import_profile(&archive).is_err(), "no overwrite");
        let names: Vec<_> = library.profiles().unwrap().into_iter().map(|p| p.name).collect();
        assert_eq!(names, ["default", "office"]);
        assert!(library.delete_profile("default").is_err());
    }

    #[test]
    #[cfg(unix)]
    fn unwritable_registry_reports_the_filesystem_error() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let library = Library::open(root.path()).unwrap();
        let registry = library.ensure_profiles_dir().unwrap();
        let original = fs::metadata(&registry).unwrap().permissions();
        fs::set_permissions(&registry, fs::Permissions::from_mode(0o555)).unwrap();
        // Privileged test runners may still create entries in a read-only directory.
        let can_create = fs::create_dir(registry.join("permission-probe")).is_ok();
        let result = library.create_profile("work");
        fs::set_permissions(&registry, original).unwrap();
        if can_create {
            assert!(result.is_ok());
            return;
        }
        let error = result.unwrap_err();
        let cause = error.downcast_ref::<std::io::Error>().unwrap();
        assert_eq!(cause.kind(), std::io::ErrorKind::PermissionDenied);
        assert!(error.to_string().contains(&cause.to_string()));
        assert!(!library.profile_path("work").unwrap().exists());
    }

    #[cfg(unix)]
    #[test]
    fn an_exported_profile_and_its_imported_chats_stay_private() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        library.create_profile("work").unwrap();
        let profile = library.profile_path("work").unwrap();
        Library::open(&profile).unwrap().create_session(None, Some("Private chat")).unwrap();
        let archive = dir.path().join("work.tar.gz");
        library.export_profile("work", &archive).unwrap();
        assert_eq!(mode(&archive), 0o600, "the archive holds the profile's chats");
        assert!(!profile.join(EXPORTED_DATABASE).exists());
        library.delete_profile("work").unwrap();
        library.import_profile(&archive).unwrap();
        assert_eq!(mode(&profile.join(mercury_engine::db::FILE)), 0o600);

        // An archive from an earlier version stored its copy readable by everyone.
        let staging = tempfile::tempdir().unwrap();
        fs::create_dir(staging.path().join("old")).unwrap();
        mercury_engine::db::snapshot(&profile, &staging.path().join("old").join(EXPORTED_DATABASE)).unwrap();
        fs::set_permissions(staging.path().join("old").join(EXPORTED_DATABASE), fs::Permissions::from_mode(0o644)).unwrap();
        let old = dir.path().join("old.tar.gz");
        assert!(Command::new("tar").arg("-czf").arg(&old).arg("-C").arg(staging.path()).arg("old").status().unwrap().success());
        library.import_profile(&old).unwrap();
        assert_eq!(mode(&library.profile_path("old").unwrap().join(mercury_engine::db::FILE)), 0o600);
        assert!(mercury_engine::db::open_existing(&library.profile_path("old").unwrap()).unwrap().is_some());
    }

    #[test]
    fn concurrent_exports_each_hold_the_chats() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        library.create_profile("work").unwrap();
        Library::open(library.profile_path("work").unwrap()).unwrap().create_session(None, Some("Kept chat")).unwrap();
        let archives: Vec<_> = (0..6).map(|i| dir.path().join(format!("work-{i}.tar.gz"))).collect();
        std::thread::scope(|scope| {
            for archive in &archives {
                let root = dir.path();
                scope.spawn(move || Library::open(root).unwrap().export_profile("work", archive).unwrap());
            }
        });
        for archive in &archives {
            let listing = Command::new("tar").arg("-tzf").arg(archive).output().unwrap();
            let entries = String::from_utf8_lossy(&listing.stdout);
            assert!(entries.lines().any(|l| l.trim_start_matches("./") == format!("work/{EXPORTED_DATABASE}")), "{}: {entries}", archive.display());
        }
    }

    #[cfg(unix)]
    #[test]
    fn an_exported_profile_with_workspace_links_imports_again() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let profile = library.create_profile("work").unwrap();
        let bin = profile.path.join("workspace/node_modules/.bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("../tool.js"), "run").unwrap();
        std::os::unix::fs::symlink("../tool.js", bin.join("tool")).unwrap();
        let archive = dir.path().join("work.tar.gz");
        library.export_profile("work", &archive).unwrap();
        library.delete_profile("work").unwrap();
        assert_eq!(library.import_profile(&archive).unwrap(), "work");
        let restored = library.profile_path("work").unwrap();
        assert_eq!(fs::read_to_string(restored.join("workspace/node_modules/tool.js")).unwrap(), "run");
        assert!(fs::symlink_metadata(restored.join("workspace/node_modules/.bin/tool")).is_err());
    }

    #[test]
    fn a_single_file_archive_reserves_no_profile_name() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let staging = tempfile::tempdir().unwrap();
        fs::write(staging.path().join("lonely"), "not a profile").unwrap();
        let archive = dir.path().join("lonely.tar.gz");
        assert!(Command::new("tar").arg("-czf").arg(&archive).arg("-C").arg(staging.path()).arg("lonely").status().unwrap().success());
        assert!(library.import_profile(&archive).is_err());
        assert!(fs::symlink_metadata(library.profile_path("lonely").unwrap()).is_err());
        library.create_profile("lonely").unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn linked_archives_import_without_reaching_outside_the_profile() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(&dir.path().join("home")).unwrap();
        let outside = dir.path().join("private.txt");
        fs::write(&outside, "secret").unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o644)).unwrap();
        let pack = |name: &str, link: &dyn Fn(&Path)| {
            let staging = tempfile::tempdir().unwrap();
            let profile = staging.path().join(name);
            fs::create_dir(&profile).unwrap();
            link(&profile);
            let archive = dir.path().join(format!("{name}.tar.gz"));
            assert!(Command::new("tar").arg("-czf").arg(&archive).arg("-C").arg(staging.path()).arg(name).status().unwrap().success());
            archive
        };
        let symlinked = pack("symlinked", &|profile| {
            std::os::unix::fs::symlink(&outside, profile.join(EXPORTED_DATABASE)).unwrap();
            std::os::unix::fs::symlink(&outside, profile.join("SOUL.md")).unwrap();
        });
        let hard_linked = pack("hard-linked", &|profile| {
            fs::write(profile.join("notes.md"), "x").unwrap();
            fs::hard_link(profile.join("notes.md"), profile.join("SOUL.md")).unwrap();
        });
        // Symbolic links are left out of the imported profile; hard links refuse the archive.
        assert_eq!(library.import_profile(&symlinked).unwrap(), "symlinked");
        let imported = library.profile_path("symlinked").unwrap();
        for name in ["SOUL.md", EXPORTED_DATABASE, mercury_engine::db::FILE] {
            assert!(fs::symlink_metadata(imported.join(name)).is_err(), "{name} is not imported as a link");
        }
        // A hard link within the profile imports as two separate files.
        assert_eq!(library.import_profile(&hard_linked).unwrap(), "hard-linked");
        let linked = library.profile_path("hard-linked").unwrap();
        fs::write(linked.join("SOUL.md"), "changed").unwrap();
        assert_eq!(fs::read_to_string(linked.join("notes.md")).unwrap(), "x", "writing one name leaves the other alone");
        assert_eq!(fs::metadata(&outside).unwrap().permissions().mode() & 0o777, 0o644);
        assert_eq!(fs::read_to_string(&outside).unwrap(), "secret");
        let names: Vec<_> = library.profiles().unwrap().into_iter().map(|p| p.name).collect();
        assert_eq!(names, ["default", "hard-linked", "symlinked"]);
        assert_eq!(fs::read_dir(library.root().join("profiles")).unwrap().count(), 2, "no staging left behind");
    }

    #[test]
    fn an_export_keeps_every_user_file_and_restores_a_wal_database() {
        let dir = tempfile::tempdir().unwrap();
        let source = Library::open(dir.path().join("source")).unwrap();
        let named = source.create_profile("work").unwrap();
        let profile = Library::open(&named.path).unwrap();
        let chat = profile.create_session(None, Some("chat")).unwrap();
        let workspace = chat.directory.join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        fs::write(workspace.join("mercury.db.notes"), "important").unwrap();
        fs::write(named.path.join("a link to notes.txt"), "notes").unwrap();
        let archive = dir.path().join("work.tar.gz");
        source.export_profile("work", &archive).unwrap();
        let target = Library::open(dir.path().join("target")).unwrap();
        target.import_profile(&archive).unwrap();
        let home = target.profile_path("work").unwrap();
        let restored = Library::open(&home).unwrap().session(&chat.id).unwrap().directory.join("workspace");
        assert_eq!(fs::read_to_string(restored.join("mercury.db.notes")).unwrap(), "important", "a nested file with the database's name");
        assert_eq!(fs::read_to_string(home.join("a link to notes.txt")).unwrap(), "notes", "a regular file whose name says link to");
        let journal = mercury_engine::db::open(&home).unwrap().query_row("PRAGMA journal_mode", [], |row| row.get::<_, String>(0)).unwrap();
        assert_eq!(journal, "wal");
    }

    #[test]
    fn an_export_preserves_database_like_filenames_and_excludes_live_database_files() {
        let dir = tempfile::tempdir().unwrap();
        let source = Library::open(dir.path().join("source")).unwrap();
        let named = source.create_profile("work").unwrap();
        let profile = Library::open(&named.path).unwrap();
        let chat = profile.create_session(None, Some("Saved chat")).unwrap();
        let (_writer, _) = mercury_engine::ConversationWriter::open(&chat.directory).unwrap();

        fs::write(named.path.join("mercury.db.setup"), b"live setup").unwrap();
        fs::write(named.path.join("mercury.db.notes"), b"root db notes\x00\xff").unwrap();
        fs::write(named.path.join("mercury.db-wal.notes"), b"root wal notes").unwrap();
        let project = named.path.join("project");
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join("mercury.db.notes"), b"project db notes").unwrap();
        fs::write(project.join("mercury.db-wal.notes"), b"project wal notes").unwrap();

        let archive = dir.path().join("work.tar.gz");
        source.export_profile("work", &archive).unwrap();
        drop(_writer);

        let output = Command::new("tar").arg("-tzf").arg(&archive).output().unwrap();
        assert!(output.status.success());
        let listing = String::from_utf8(output.stdout).unwrap();
        let entries: Vec<&str> = listing.lines().map(|line| line.trim_start_matches("./")).collect();
        for excluded in LIVE_DATABASE_FILES {
            assert!(!entries.contains(&format!("work/{excluded}").as_str()), "live db file leaked: {excluded}");
        }
        assert!(entries.contains(&format!("work/{EXPORTED_DATABASE}").as_str()));
        assert!(entries.contains(&"work/mercury.db.notes"));
        assert!(entries.contains(&"work/mercury.db-wal.notes"));
        assert!(entries.contains(&"work/project/mercury.db.notes"));
        assert!(entries.contains(&"work/project/mercury.db-wal.notes"));

        let target = Library::open(dir.path().join("target")).unwrap();
        target.import_profile(&archive).unwrap();
        let restored = target.profile_path("work").unwrap();
        assert_eq!(fs::read(restored.join("mercury.db.notes")).unwrap(), b"root db notes\x00\xff");
        assert_eq!(fs::read(restored.join("mercury.db-wal.notes")).unwrap(), b"root wal notes");
        assert_eq!(fs::read(restored.join("project/mercury.db.notes")).unwrap(), b"project db notes");
        assert_eq!(fs::read(restored.join("project/mercury.db-wal.notes")).unwrap(), b"project wal notes");
        assert_eq!(Library::open(&restored).unwrap().session(&chat.id).unwrap().title, "Saved chat");

        // A journal mixed into a snapshot must never be replayed on first open.
        let mixed = dir.path().join("mixed");
        fs::create_dir(&mixed).unwrap();
        fs::write(mixed.join(EXPORTED_DATABASE), b"snapshot").unwrap();
        fs::write(mixed.join("mercury.db-wal"), b"foreign journal").unwrap();
        assert!(Command::new("tar").current_dir(dir.path()).arg("-czf").arg(&archive).arg("mixed").status().unwrap().success());
        assert!(target.import_profile(&archive).unwrap_err().to_string().contains("mixes a database snapshot"));
        assert!(!target.profiles_dir().join("mixed").exists());
    }

    #[test]
    fn an_export_excludes_hard_links_to_the_live_database() {
        let dir = tempfile::tempdir().unwrap();
        let source = Library::open(dir.path().join("source")).unwrap();
        let profile = source.create_profile("hardlink").unwrap().path;
        let chat = Library::open(&profile).unwrap().create_session(None, Some("Hard-linked database")).unwrap();
        // Use a distinct name so this exercises a true hard-link alias on both
        // case-sensitive and case-insensitive filesystems.
        let alias = "db-hardlink-alias.bin";
        fs::hard_link(
            profile.join(mercury_engine::db::FILE),
            profile.join(alias),
        ).unwrap();

        fs::write(profile.join("gateway-restarts.sqlite3"), "local receipt").unwrap();
        fs::hard_link(profile.join("gateway-restarts.sqlite3"), profile.join("restart-alias.bin")).unwrap();
        fs::write(profile.join("gateway-restarts.sqlite3.notes"), "notes").unwrap();
        let archive = dir.path().join("hardlink.tar.gz");
        source.export_profile("hardlink", &archive).unwrap();
        let output = Command::new("tar").arg("-tzf").arg(&archive).output().unwrap();
        assert!(output.status.success());
        let listing = String::from_utf8(output.stdout).unwrap();
        assert!(!listing.lines().any(|entry| entry == "hardlink/restart-alias.bin"));
        assert!(listing.lines().any(|entry| entry == "hardlink/gateway-restarts.sqlite3.notes"));
        assert!(!listing.lines().any(|entry| entry == format!("hardlink/{alias}")),
            "a hard link to the live database must not be copied into the archive");

        let target = Library::open(dir.path().join("target")).unwrap();
        target.import_profile(&archive).unwrap();
        let restored = target.profile_path("hardlink").unwrap();
        assert_eq!(Library::open(&restored).unwrap().session(&chat.id).unwrap().title, "Hard-linked database");
    }

    #[test]
    fn an_export_distinguishes_case_aliases_from_separate_user_files() {
        let dir = tempfile::tempdir().unwrap();
        let probe_lower = dir.path().join("case-probe.txt");
        let probe_upper = dir.path().join("CASE-PROBE.TXT");
        fs::write(&probe_lower, b"probe").unwrap();
        let case_insensitive = probe_upper.try_exists().unwrap();

        if case_insensitive {
            let source = Library::open(dir.path().join("source")).unwrap();
            let named = source.create_profile("alias").unwrap();
            let chat = Library::open(&named.path).unwrap().create_session(None, Some("Alias chat")).unwrap();
            fs::rename(named.path.join(mercury_engine::db::FILE), named.path.join("MERCURY.DB")).unwrap();
            fs::write(named.path.join("Mercury.db.setup"), b"setup alias").unwrap();
            let archive = dir.path().join("alias.tar.gz");
            source.export_profile("alias", &archive).unwrap();

            let output = Command::new("tar").arg("-tzf").arg(&archive).output().unwrap();
            assert!(output.status.success());
            let listing = String::from_utf8(output.stdout).unwrap();
            let entries: Vec<&str> = listing.lines().map(|line| line.trim_start_matches("./")).collect();
            assert!(!entries.iter().any(|entry| entry.eq_ignore_ascii_case("alias/mercury.db")));
            assert!(!entries.iter().any(|entry| entry.eq_ignore_ascii_case("alias/mercury.db.setup")));
            assert!(entries.contains(&format!("alias/{EXPORTED_DATABASE}").as_str()));

            let target = Library::open(dir.path().join("target")).unwrap();
            target.import_profile(&archive).unwrap();
            let restored = target.profile_path("alias").unwrap();
            assert_eq!(Library::open(&restored).unwrap().session(&chat.id).unwrap().title, "Alias chat");
        } else {
            // Case-sensitive filesystem: distinct differently-cased user files must be preserved.
            let source = Library::open(dir.path().join("source")).unwrap();
            let named = source.create_profile("work").unwrap();
            let chat = Library::open(&named.path).unwrap().create_session(None, Some("Distinct chat")).unwrap();
            fs::write(named.path.join("MERCURY.DB"), b"separate user db").unwrap();
            fs::write(named.path.join("Mercury.db-wal"), b"separate user wal").unwrap();
            let archive = dir.path().join("work.tar.gz");
            source.export_profile("work", &archive).unwrap();

            let target = Library::open(dir.path().join("target")).unwrap();
            target.import_profile(&archive).unwrap();
            let restored = target.profile_path("work").unwrap();
            assert_eq!(fs::read(restored.join("MERCURY.DB")).unwrap(), b"separate user db");
            assert_eq!(fs::read(restored.join("Mercury.db-wal")).unwrap(), b"separate user wal");
            assert_eq!(Library::open(&restored).unwrap().session(&chat.id).unwrap().title, "Distinct chat");

            // A symlink resolving to the same underlying file simulates a case alias and must be excluded.
            #[cfg(unix)]
            {
                let alias = source.create_profile("alias").unwrap();
                let alias_chat = Library::open(&alias.path).unwrap().create_session(None, Some("Aliased chat")).unwrap();
                fs::write(alias.path.join("mercury.db.setup"), b"setup").unwrap();
                std::os::unix::fs::symlink(alias.path.join(mercury_engine::db::FILE), alias.path.join("MERCURY.DB")).unwrap();
                std::os::unix::fs::symlink(alias.path.join("mercury.db.setup"), alias.path.join("Mercury.db.setup")).unwrap();
                let alias_archive = dir.path().join("alias.tar.gz");
                source.export_profile("alias", &alias_archive).unwrap();

                let output = Command::new("tar").arg("-tzf").arg(&alias_archive).output().unwrap();
                assert!(output.status.success());
                let listing = String::from_utf8(output.stdout).unwrap();
                let entries: Vec<&str> = listing.lines().map(|line| line.trim_start_matches("./")).collect();
                assert!(!entries.iter().any(|entry| entry.eq_ignore_ascii_case("alias/mercury.db")));
                assert!(!entries.iter().any(|entry| entry.eq_ignore_ascii_case("alias/mercury.db.setup")));
                assert!(entries.contains(&format!("alias/{EXPORTED_DATABASE}").as_str()));

                target.import_profile(&alias_archive).unwrap();
                let restored_alias = target.profile_path("alias").unwrap();
                assert_eq!(Library::open(&restored_alias).unwrap().session(&alias_chat.id).unwrap().title, "Aliased chat");
            }
        }
    }

    #[test]
    fn a_moved_profile_keeps_its_python_memory_projection() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let named = library.create_profile("work").unwrap();
        owned_projection(&named.path, &named.path);
        library.rename_profile("work", "office").unwrap();
        let moved = library.profile_path("office").unwrap();
        assert_eq!(claimed(&moved), ordinary(&fs::canonicalize(&moved).unwrap()).to_string_lossy());
        let archive = dir.path().join("office.mercury-profile.tar.gz");
        library.export_profile("office", &archive).unwrap();
        let legacy = dir.path().join("office.hermes-profile.tar.gz");
        fs::copy(&archive, &legacy).unwrap();
        let other = Library::open(dir.path().join("legacy")).unwrap();
        assert_eq!(other.import_profile(&legacy).unwrap(), "office");
        let target = Library::open(dir.path().join("elsewhere")).unwrap();
        target.import_profile(&archive).unwrap();
        let imported = target.profile_path("office").unwrap();
        assert_eq!(claimed(&imported), ordinary(&fs::canonicalize(&imported).unwrap()).to_string_lossy());
        // A file the app did not make is left for the memory host to refuse.
        let foreign = target.create_profile("foreign").unwrap();
        rusqlite::Connection::open(foreign.path.join("state.db")).unwrap().execute_batch("CREATE TABLE projection_owner (home TEXT NOT NULL); INSERT INTO projection_owner VALUES ('/elsewhere');").unwrap();
        target.rename_profile("foreign", "kept").unwrap();
        assert_eq!(claimed(&target.profile_path("kept").unwrap()), "/elsewhere");
    }

    #[test]
    fn a_rename_interrupted_after_the_move_binds_the_projection_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap();
        let office = library.profile_path("office").unwrap();
        // The folder moved and the process stopped before the projection was bound: the state the
        // old order left when it wrote the owner first and stopped before fs::rename.
        let previous = ordinary(&work.path);
        fs::rename(&work.path, &office).unwrap();
        owned_projection(&office, &previous);
        assert_eq!(claimed(&office), previous.to_string_lossy(), "the projection names the folder that moved away");
        Library::open(&office).unwrap();
        assert_eq!(claimed(&office), ordinary(&fs::canonicalize(&office).unwrap()).to_string_lossy(), "the projection follows the folder that exists");
        Library::open(&office).unwrap();
        assert_eq!(listed(&library), ["default", "office"], "one usable profile under the new name");
        assert_eq!(claimed(&office), ordinary(&fs::canonicalize(&office).unwrap()).to_string_lossy(), "recovery repeats without changing anything");
    }

    #[test]
    fn a_rename_interrupted_before_the_move_binds_the_projection_to_the_old_name() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap();
        owned_projection(&work.path, dir.path().join("profiles").join("office"));
        assert!(!library.profile_path("office").unwrap().exists(), "the destination the projection names was never created");
        Library::open(&work.path).unwrap();
        assert_eq!(claimed(&work.path), ordinary(&work.path).to_string_lossy(), "the projection comes back to the folder that exists");
        Library::open(&work.path).unwrap();
        assert_eq!(listed(&library), ["default", "work"]);
        // A rename after the repair still moves the profile and binds the projection.
        library.rename_profile("work", "home").unwrap();
        let home = library.profile_path("home").unwrap();
        assert_eq!(claimed(&home), ordinary(&fs::canonicalize(&home).unwrap()).to_string_lossy());
    }

    #[test]
    fn a_destination_conflict_leaves_both_profiles_bound_to_their_folders() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap();
        let office = library.create_profile("office").unwrap();
        owned_projection(&work.path, ordinary(&work.path));
        owned_projection(&office.path, ordinary(&office.path));
        assert_eq!(library.rename_profile("work", "office").unwrap_err().to_string(), "A profile with that name already exists");
        assert_eq!(claimed(&work.path), ordinary(&work.path).to_string_lossy(), "the refused rename wrote nothing");
        assert!(!dir.path().join(RENAME_RECORD).exists(), "the refused rename leaves no record");
        assert_eq!(claimed(&office.path), ordinary(&office.path).to_string_lossy());
        assert_eq!(listed(&library), ["default", "office", "work"]);
        // Neither profile is left asking for a repair.
        Library::open(&work.path).unwrap();
        Library::open(&office.path).unwrap();
        assert_eq!(claimed(&office.path), ordinary(&office.path).to_string_lossy());
    }

    #[test]
    fn a_projection_that_names_another_profile_is_never_rebound() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap();
        owned_projection(&work.path, ordinary(&work.path));
        // A copy inside this store still names the folder it was copied from, so the host refuses it.
        let copy = library.create_profile("copied").unwrap();
        owned_projection(&copy.path, ordinary(&work.path));
        Library::open(&copy.path).unwrap();
        assert_eq!(claimed(&copy.path), ordinary(&work.path).to_string_lossy());
        // A profile restored from another installation names a folder outside this store.
        let elsewhere = library.create_profile("elsewhere").unwrap();
        owned_projection(&elsewhere.path, dir.path().join("other").join("profiles").join("elsewhere"));
        Library::open(&elsewhere.path).unwrap();
        assert_eq!(claimed(&elsewhere.path), ordinary(&dir.path().join("other").join("profiles").join("elsewhere")).to_string_lossy());
    }

    #[test]
    fn a_projection_naming_no_single_folder_refuses_the_rename_before_the_move() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap();
        owned_projection(&work.path, &work.path);
        rusqlite::Connection::open(work.path.join("state.db")).unwrap().execute("INSERT INTO projection_owner VALUES ('/second')", []).unwrap();
        assert!(library.rename_profile("work", "office").unwrap_err().to_string().contains("does not name exactly one profile"));
        assert!(work.path.is_dir() && !library.profile_path("office").unwrap().exists(), "the refusal leaves the folder where it was");
        // Opening the profile neither fails on the ambiguity nor clears it behind the host's back.
        Library::open(&work.path).unwrap();
        let rows = rusqlite::Connection::open(work.path.join("state.db")).unwrap().query_row("SELECT count(*) FROM projection_owner", [], |row| row.get::<_, i64>(0)).unwrap();
        assert_eq!(rows, 2);
    }

    #[test]
    fn a_damaged_projection_does_not_block_a_rename() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap();
        fs::write(work.path.join("state.db"), "not a database").unwrap();
        library.rename_profile("work", "office").unwrap();
        assert_eq!(fs::read_to_string(library.profile_path("office").unwrap().join("state.db")).unwrap(), "not a database", "a file the app did not make moves untouched");
    }

    #[cfg(windows)]
    #[test]
    fn a_locked_profile_keeps_its_name_and_its_projection() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap();
        owned_projection(&work.path, ordinary(&work.path));
        let _held = fs::OpenOptions::new().create_new(true).write(true).share_mode(0).open(work.path.join("held.txt")).unwrap();
        assert!(library.rename_profile("work", "office").is_err(), "the move fails while a file inside the folder is held");
        assert!(work.path.is_dir() && !library.profile_path("office").unwrap().exists());
        assert_eq!(claimed(&work.path), ordinary(&work.path).to_string_lossy(), "nothing was written to the projection before the move");
        assert!(!dir.path().join(RENAME_RECORD).exists(), "a move that never ran leaves no record");
    }

    #[test]
    fn a_cross_registry_import_binds_the_staged_copy_before_publishing_it() {
        let dir = tempfile::tempdir().unwrap();
        let source = Library::open(dir.path().join("one")).unwrap();
        let work = source.create_profile("work").unwrap();
        owned_projection(&work.path, ordinary(&work.path));
        let archive = dir.path().join("work.tar.gz");
        source.export_profile("work", &archive).unwrap();
        let target = Library::open(dir.path().join("two")).unwrap();
        // The whole staging phase a real import runs before its commit point: unpacked, validated and
        // bound, with nothing published. A stop here leaves no profile at all.
        let (staging, name) = target.stage_import(&archive).unwrap();
        let published = target.profiles_dir().join(&name);
        assert_eq!(claimed(&staging.path().join(&name)), ordinary(&fs::canonicalize(target.profiles_dir()).unwrap().join("work")).to_string_lossy(), "the staged copy names the destination, not the registry it was exported from");
        assert!(!published.exists(), "nothing is published before its projection is bound");
        // The commit point, exactly as `import_profile` runs it.
        fs::rename(staging.path().join(&name), &published).unwrap();
        drop(staging);
        assert_eq!(claimed(&published), ordinary(&fs::canonicalize(&published).unwrap()).to_string_lossy(), "a stop after the move leaves the import naming its destination");
        Library::open(&published).unwrap();
        assert_eq!(claimed(&published), ordinary(&fs::canonicalize(&published).unwrap()).to_string_lossy(), "reopening the imported profile has nothing to repair");
        // A retry after that stop imports the same archive over the same name.
        fs::remove_dir_all(&published).unwrap();
        assert_eq!(target.import_profile(&archive).unwrap(), "work");
        assert_eq!(claimed(&published), ordinary(&fs::canonicalize(&published).unwrap()).to_string_lossy());
    }

    #[test]
    fn a_created_name_finishes_the_rename_recorded_under_it() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap();
        owned_projection(&work.path, ordinary(&work.path));
        let office = library.profile_path("office").unwrap();
        // A rename records where the profile goes before it moves the folder, then binds the
        // projection. The process stops between the two.
        library.record_rename("work", "office").unwrap();
        fs::rename(&work.path, &office).unwrap();
        assert_eq!(claimed(&office), ordinary(&work.path).to_string_lossy(), "the moved folder still names the name it left");
        // The old name is handed to a new profile through the registry before Office is opened.
        library.create_profile("work").unwrap();
        assert_eq!(claimed(&office), ordinary(&fs::canonicalize(&office).unwrap()).to_string_lossy(), "reusing the name finishes the committed rename first");
        assert!(!dir.path().join(RENAME_RECORD).exists(), "the finished rename leaves no record");
        assert_eq!(listed(&library), ["default", "office", "work"], "the new Work is a profile in its own right");
        assert!(!library.profile_path("work").unwrap().join("state.db").exists(), "the new Work never received the moved projection");
    }

    #[test]
    fn a_rename_stopped_before_binding_is_finished_by_the_next_open() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap();
        owned_projection(&work.path, ordinary(&work.path));
        let office = library.profile_path("office").unwrap();
        library.record_rename("work", "office").unwrap();
        fs::rename(&work.path, &office).unwrap();
        // Opening the destination finishes what the rename recorded, without waiting for the old
        // name to be reused or for another locked change.
        Library::open(&office).unwrap();
        assert_eq!(claimed(&office), ordinary(&fs::canonicalize(&office).unwrap()).to_string_lossy(), "the record names this folder, so opening it binds the projection");
        assert!(!dir.path().join(RENAME_RECORD).exists(), "the finished rename leaves no record");
    }

    #[test]
    fn a_rename_recorded_but_never_moved_leaves_the_profile_alone() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap();
        owned_projection(&work.path, ordinary(&work.path));
        // The record is written, then the process stops before `fs::rename`.
        library.record_rename("work", "office").unwrap();
        Library::open(&work.path).unwrap();
        assert_eq!(claimed(&work.path), ordinary(&work.path).to_string_lossy(), "the folder never moved, so its projection stays");
        // The next locked change resolves the record instead of letting it outlive its move.
        library.rename_profile("work", "office").unwrap();
        let office = library.profile_path("office").unwrap();
        assert_eq!(claimed(&office), ordinary(&fs::canonicalize(&office).unwrap()).to_string_lossy());
        assert!(!dir.path().join(RENAME_RECORD).exists(), "a finished rename leaves no record");
    }

    #[test]
    fn an_open_never_clears_a_record_that_names_another_profile() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap();
        owned_projection(&work.path, ordinary(&work.path));
        // A rename in flight has recorded its destination but has not moved the folder yet. Opening
        // the source must not decide the move never landed while that rename may still be running.
        library.record_rename("work", "office").unwrap();
        Library::open(&work.path).unwrap();
        assert_eq!(claimed(&work.path), ordinary(&work.path).to_string_lossy());
        assert!(dir.path().join(RENAME_RECORD).exists(), "the record outlives an open that cannot judge it");
    }

    #[test]
    fn the_app_and_the_memory_host_compare_ordinary_paths() {
        // The rewrite is idempotent wherever it runs, and every form Windows hands back maps to the
        // path the host compares against.
        let cases = [
            (r"C:\Users\me\profiles\work", r"C:\Users\me\profiles\work"),
            (r"\\?\C:\Users\me\profiles\work", r"C:\Users\me\profiles\work"),
            (r"\\?\C:\", r"C:\"),
            (r"\\?\C:", r"\\?\C:"),
            (r"\\?\C:/Users", r"\\?\C:/Users"),
            (r"\\?\Volume{abc}\profiles", r"\\?\Volume{abc}\profiles"),
            (r"\\?\UNC\server\share\profiles\work", r"\\server\share\profiles\work"),
            (r"\\?\UNC\", r"\\"),
            ("work", "work"),
            ("/home/me/profiles/work", "/home/me/profiles/work"),
        ];
        for (raw, expected) in cases {
            assert_eq!(ordinary(Path::new(raw)), PathBuf::from(expected), "{raw}");
        }
    }

    #[test]
    fn a_projection_with_the_wrong_markers_is_not_app_owned() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap();
        // The app's id, another schema version: not a projection this app may point anywhere.
        rusqlite::Connection::open(work.path.join("state.db")).unwrap().execute_batch(&format!(
            "PRAGMA application_id={PROJECTION_APPLICATION_ID}; PRAGMA user_version={}; CREATE TABLE projection_owner (home TEXT NOT NULL); INSERT INTO projection_owner VALUES ('/elsewhere');",
            PROJECTION_VERSION + 1,
        )).unwrap();
        library.rename_profile("work", "office").unwrap();
        assert_eq!(claimed(&library.profile_path("office").unwrap()), "/elsewhere", "a file with the app's id and another schema version is not bound");
        // The version, another id: likewise left for the host.
        let other = library.create_profile("other").unwrap();
        rusqlite::Connection::open(other.path.join("state.db")).unwrap().execute_batch(&format!(
            "PRAGMA application_id={}; PRAGMA user_version={PROJECTION_VERSION}; CREATE TABLE projection_owner (home TEXT NOT NULL); INSERT INTO projection_owner VALUES ('/elsewhere');",
            PROJECTION_APPLICATION_ID + 1,
        )).unwrap();
        library.rename_profile("other", "kept").unwrap();
        assert_eq!(claimed(&library.profile_path("kept").unwrap()), "/elsewhere", "a file with the version and another id is not bound");
    }

    #[test]
    fn clearing_a_rename_record_that_cannot_be_removed_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        // Nothing to clear is not an error, so a finished rename can be opened again.
        clear_rename_record(dir.path()).unwrap();
        // A record that cannot be removed is reported instead of being swallowed as "already gone".
        fs::create_dir(dir.path().join(RENAME_RECORD)).unwrap();
        assert!(clear_rename_record(dir.path()).is_err(), "a record that cannot be removed is an error");
    }

    #[test]
    fn a_record_that_names_no_valid_profile_is_dropped_without_binding() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let office = library.create_profile("office").unwrap();
        owned_projection(&office.path, dir.path().join("elsewhere").join("profiles").join("office"));
        // A record this app never writes (a damaged or hand-edited file) must not drive a binding.
        fs::write(dir.path().join(RENAME_RECORD), r#"{"from":"../work","to":"office"}"#).unwrap();
        finish_recorded_rename(dir.path(), |_| true).unwrap();
        assert_eq!(claimed(&office.path), ordinary(&dir.path().join("elsewhere").join("profiles").join("office")).to_string_lossy(), "an invalid record binds nothing");
        assert!(!dir.path().join(RENAME_RECORD).exists(), "an invalid record is dropped");
    }

    #[test]
    fn a_copy_whose_source_was_deleted_is_not_rebound_when_its_name_is_reused() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap();
        owned_projection(&work.path, ordinary(&work.path));
        let copy = library.create_profile("copied").unwrap();
        owned_projection(&copy.path, ordinary(&work.path));
        fs::remove_dir_all(&work.path).unwrap();
        // No rename recorded this move, so the reused name says nothing about the copy.
        library.create_profile("work").unwrap();
        Library::open(&copy.path).unwrap();
        assert_eq!(claimed(&copy.path), ordinary(&work.path).to_string_lossy(), "only a recorded rename, never a reused name on its own, rebinds a projection");
    }

    #[test]
    fn an_open_leaves_the_record_of_a_rename_that_replaced_the_one_it_judged() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        // Office moved off `work` and stopped before binding, so opening Office has a record to finish:
        // this is the record that opener reads before it reaches the registry lock.
        let work = library.create_profile("work").unwrap();
        owned_projection(&work.path, ordinary(&work.path));
        library.record_rename("work", "office").unwrap();
        let office = library.profile_path("office").unwrap();
        fs::rename(&work.path, &office).unwrap();
        let judged = RenameRecord { from: "work".into(), to: "office".into() };
        // A locked mutation finishes that repair and then starts `studio` -> `lab`, which stops after
        // its move: the shared record now names Lab, and nothing else explains the move.
        finish_recorded_rename(dir.path(), |_| true).unwrap();
        let studio = library.create_profile("studio").unwrap();
        owned_projection(&studio.path, ordinary(&studio.path));
        library.record_rename("studio", "lab").unwrap();
        let lab = library.profile_path("lab").unwrap();
        fs::rename(&studio.path, &lab).unwrap();
        assert_eq!(claimed(&lab), ordinary(&studio.path).to_string_lossy(), "the moved folder still names the name it left");
        // The older opener now clears what it judged, which is no longer there.
        clear_judged_rename_record(dir.path(), &judged).unwrap();
        assert!(dir.path().join(RENAME_RECORD).is_file(), "an older recovery never removes a newer rename's record");
        // Reusing Studio finishes the newer rename, so Lab's projection follows the folder that exists.
        library.create_profile("studio").unwrap();
        assert_eq!(claimed(&lab), ordinary(&fs::canonicalize(&lab).unwrap()).to_string_lossy(), "the newer repair survived the older opener");
        assert!(!dir.path().join(RENAME_RECORD).exists(), "the finished rename leaves no record");
        Library::open(&lab).unwrap();
        assert_eq!(claimed(&lab), ordinary(&fs::canonicalize(&lab).unwrap()).to_string_lossy(), "Lab stays usable");
    }

    #[test]
    fn a_soul_that_cannot_be_read_is_an_error_not_an_empty_one() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap();
        fs::create_dir(work.path.join("SOUL.md")).unwrap();
        let error = library.profile_soul_snapshot("work").unwrap_err();
        assert!(format!("{error:#}").contains("Could not read"), "an unreadable SOUL is reported, not shown empty: {error:#}");
    }

    #[test]
    fn healthy_opens_skip_the_lock_but_initialization_and_repair_take_it() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap();
        owned_projection(&work.path, ordinary(&work.path));
        let opened = Library::open(&work.path).unwrap();
        let chat = opened.create_session(None, Some("Completed chat")).unwrap();
        let mut history = mercury_engine::History::default();
        history.turns.push(mercury_engine::Turn {
            message_times: vec![],
            prompt: "Summarize these notes".into(), model: "fixture".into(), context: String::new(),
            attachments: vec![], entries: vec![], status: mercury_engine::Status::Complete,
        });
        crate::tests::save_history(&chat.directory, &history);
        assert!(opened.touch_session(&chat.id).unwrap().last_active.is_some());
        let idle = opened.create_session(None, Some("Idle chat")).unwrap();
        let first = opened.create_bot("First", "", "", "").unwrap();
        let second = opened.create_bot("Second", "", "", "").unwrap();
        let group = opened.create_group("Team", &[first.name, second.name]).unwrap();
        let group_chat = opened.group_chat(&group.id).unwrap();
        fs::remove_file(dir.path().join("profiles.lock")).unwrap();
        fs::remove_file(work.path.join("library.lock")).unwrap();
        // Recorded activity, an idle chat and a registered group do not need repairs.
        let reopened = Library::open(&work.path).unwrap();
        assert!(!dir.path().join("profiles.lock").exists(), "a healthy open takes no lock");
        assert!(!work.path.join("library.lock").exists(), "a healthy open does not enter the catalog writer");
        assert_eq!(reopened.identity(), opened.identity());
        assert_eq!(reopened.session(&chat.id).unwrap().title, "Completed chat");
        assert_eq!(reopened.session(&idle.id).unwrap().title, "Idle chat");
        assert_eq!(reopened.session(&group_chat.id).unwrap().bot, group_chat.bot);
        assert_eq!(claimed(&work.path), ordinary(&work.path).to_string_lossy());
        // A record to finish makes the same open take it.
        library.record_rename("work", "office").unwrap();
        let office = library.profile_path("office").unwrap();
        fs::rename(&work.path, &office).unwrap();
        assert!(!dir.path().join("profiles.lock").exists());
        Library::open(&office).unwrap();
        assert!(dir.path().join("profiles.lock").exists(), "an open with a record to finish holds the registry lock");
        assert_eq!(claimed(&office), ordinary(&fs::canonicalize(&office).unwrap()).to_string_lossy());
        // A profile with no projection at all has nothing to repair either.
        let bare = library.create_profile("bare").unwrap().path;
        fs::remove_file(dir.path().join("profiles.lock")).unwrap();
        Library::open(&bare).unwrap();
        assert!(dir.path().join("profiles.lock").exists(), "initializing a bare profile takes the lock");
        fs::remove_file(dir.path().join("profiles.lock")).unwrap();
        Library::open(&bare).unwrap();
        assert!(!dir.path().join("profiles.lock").exists(), "a profile with no projection takes no lock");
    }

    #[test]
    fn named_open_repairs_activity_and_session_deletion_independently() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap();
        let opened = Library::open(&work.path).unwrap();
        let lock = dir.path().join("profiles.lock");

        opened.with_catalog(true, |catalog| {
            catalog.activity_migrated = false;
            assert!(catalog.pending_deletion.is_empty());
            Ok(())
        }).unwrap();
        fs::remove_file(&lock).unwrap();
        let reopened = Library::open(&work.path).unwrap();
        assert!(lock.is_file(), "an unfinished activity migration takes the registry lock");
        assert!(reopened.with_catalog(false, |catalog| Ok(catalog.activity_migrated)).unwrap());

        let chat = reopened.create_session(None, Some("Archived chat")).unwrap();
        // The catalog commit finished before the process could remove the session files.
        reopened.with_catalog(true, |catalog| {
            assert!(catalog.activity_migrated);
            catalog.active_session = None;
            catalog.sessions.retain(|record| record.id != chat.id);
            catalog.pending_deletion.push(chat.id.clone());
            Ok(())
        }).unwrap();
        assert!(chat.directory.is_dir());
        fs::remove_file(&lock).unwrap();
        let recovered = Library::open(&work.path).unwrap();
        assert!(lock.is_file(), "a pending session deletion takes the registry lock");
        assert!(!chat.directory.exists());
        assert!(recovered.with_catalog(false, |catalog| Ok(catalog.pending_deletion.is_empty())).unwrap());
    }

    #[test]
    fn a_registry_lock_must_be_a_regular_file() {
        // A lock that is not a regular file is refused, not opened.
        let hostile = tempfile::tempdir().unwrap();
        fs::create_dir(hostile.path().join("profiles.lock")).unwrap();
        let error = Library::open(hostile.path()).unwrap().lock_profiles().unwrap_err();
        assert_eq!(error.to_string(), "Profile lock must be a regular file");
    }

    #[test]
    fn a_cleanup_keeps_a_record_for_the_same_source_and_another_destination() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        library.create_profile("work").unwrap();
        // The record a pass read was `work` -> `office`; the file now reads `work` -> `home`, another
        // rename of the same profile, so it is a different record and must survive.
        write_rename_record(dir.path(), "work", "office").unwrap();
        let judged = RenameRecord { from: "work".into(), to: "office".into() };
        write_rename_record(dir.path(), "work", "home").unwrap();
        clear_judged_rename_record(dir.path(), &judged).unwrap();
        assert!(dir.path().join(RENAME_RECORD).is_file(), "another destination is another record");
        // The record this pass read is the one it clears.
        let judged = RenameRecord { from: "work".into(), to: "home".into() };
        clear_judged_rename_record(dir.path(), &judged).unwrap();
        assert!(!dir.path().join(RENAME_RECORD).exists(), "the record that was read is cleared");
    }

    #[test]
    fn an_open_handed_the_registry_lock_takes_no_other() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap();
        owned_projection(&work.path, ordinary(&work.path));
        library.record_rename("work", "office").unwrap();
        let office = library.profile_path("office").unwrap();
        fs::rename(&work.path, &office).unwrap();
        fs::remove_file(dir.path().join("profiles.lock")).unwrap();
        // An export hands the registry lock it holds to the open it makes, so the recovery uses that
        // lock and takes no second one: an open never waits for a lock its own caller holds.
        let held = tempfile::tempfile().unwrap();
        Library::open_holding(&office, Some(&held)).unwrap();
        assert!(!dir.path().join("profiles.lock").exists(), "an open handed a lock takes none");
        assert_eq!(claimed(&office), ordinary(&fs::canonicalize(&office).unwrap()).to_string_lossy(), "the recovery still binds the projection");
        assert!(!dir.path().join(RENAME_RECORD).exists(), "the finished rename leaves no record");
    }

    #[test]
    fn an_open_clears_a_record_left_after_its_bind() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap();
        owned_projection(&work.path, ordinary(&work.path));
        library.record_rename("work", "office").unwrap();
        let office = library.profile_path("office").unwrap();
        fs::rename(&work.path, &office).unwrap();
        // The move ran and the projection was bound, then the process stopped before the record went.
        bind_projection(&office).unwrap();
        assert_eq!(claimed(&office), ordinary(&fs::canonicalize(&office).unwrap()).to_string_lossy());
        assert!(dir.path().join(RENAME_RECORD).is_file(), "the record outlived its bind");
        // Nothing is left to bind, but the record still has to go: a later rename must not inherit it.
        Library::open(&office).unwrap();
        assert!(!dir.path().join(RENAME_RECORD).exists(), "an open clears the record of a bind that already ran");
    }

    #[test]
    fn a_stale_plugin_save_after_deletion_does_not_recreate_the_profile() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap().path;
        assert!(work.join(mercury_engine::profile_home::IDENTITY_FILE).is_file(), "creation records the profile's identity");
        // The window that opened the profile before it was deleted elsewhere.
        let window = Library::open(&work).unwrap();
        library.delete_profile("work").unwrap();
        let empty = serde_json::Map::new();
        let error = window.set_plugin_config("kit", &empty).expect_err("a deleted profile refuses a stale save");
        assert!(format!("{error:#}").contains("no longer exists"), "{error:#}");
        assert!(!work.exists(), "a stale plugin save must not recreate a deleted profile");
    }

    #[test]
    fn a_stale_soul_edit_after_a_rename_does_not_recreate_the_old_name() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap().path;
        let (_, identity) = library.profile_soul_snapshot("work").unwrap();
        library.rename_profile("work", "office").unwrap();
        let error = library.set_profile_soul("work", "stale persona", identity.as_deref()).expect_err("a renamed profile refuses a stale SOUL edit");
        assert!(format!("{error:#}").contains("no longer exists"), "{error:#}");
        assert!(!work.exists(), "a stale SOUL edit must not recreate the old folder");
        assert!(!library.profile_soul("office").unwrap().contains("stale"), "the renamed profile keeps its own SOUL");
    }

    #[test]
    fn a_recreated_name_is_not_the_profile_a_stale_editor_opened() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap().path;
        let (_, identity) = library.profile_soul_snapshot("work").unwrap();
        let window = Library::open(&work).unwrap();
        library.set_profile_soul("work", "the first profile", window.identity()).unwrap();
        library.delete_profile("work").unwrap();
        library.create_profile("work").unwrap();
        assert_ne!(library.profile_soul_snapshot("work").unwrap().1, identity, "a created profile is a new profile");
        let error = library.set_profile_soul("work", "stale persona", identity.as_deref()).expect_err("a recreated name refuses a stale SOUL edit");
        assert!(format!("{error:#}").contains("created again"), "{error:#}");
        assert_eq!(library.profile_soul("work").unwrap(), "", "the replacement keeps its own SOUL");
        let error = window.set_plugin_config("kit", &serde_json::Map::new()).expect_err("a recreated name refuses a stale plugin save");
        assert!(format!("{error:#}").contains("created again"), "{error:#}");
        assert!(!work.join("plugin-data").exists(), "the replacement's plugin data is untouched");
    }

    #[test]
    fn an_imported_profile_is_not_the_one_an_archive_was_exported_from() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        library.create_profile("work").unwrap();
        let (_, identity) = library.profile_soul_snapshot("work").unwrap();
        library.set_profile_soul("work", "the exported profile", None).unwrap();
        let archive = dir.path().join("work.tar.gz");
        library.export_profile("work", &archive).unwrap();
        library.delete_profile("work").unwrap();
        library.import_profile(&archive).unwrap();
        let error = library.set_profile_soul("work", "stale persona", identity.as_deref()).expect_err("the restored profile is a new profile");
        assert!(format!("{error:#}").contains("created again"), "{error:#}");
        assert_eq!(library.profile_soul("work").unwrap(), "the exported profile");
    }

    #[test]
    fn a_soul_read_error_is_not_treated_as_a_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap().path;
        let soul = work.join("SOUL.md");
        assert!(library.profile_soul_snapshot("work").unwrap().0.is_empty());
        fs::create_dir(&soul).unwrap();

        let error = library.profile_soul_snapshot("work").unwrap_err();
        assert_eq!(error.to_string(), format!("Could not read {}", soul.display()));
        assert_ne!(error.downcast_ref::<std::io::Error>().unwrap().kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn a_current_profile_saves_its_soul_and_plugin_settings() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap().path;
        let window = Library::open(&work).unwrap();
        library.set_profile_soul("work", "You are focused.", window.identity()).unwrap();
        assert_eq!(library.profile_soul("work").unwrap(), "You are focused.");
        let values = serde_json::json!({"volume":"quiet"}).as_object().unwrap().clone();
        window.set_plugin_config("kit", &values).unwrap();
        assert_eq!(mercury_engine::plugins::config(&work, "kit"), values);
        let form = std::collections::BTreeMap::from([("volume".into(), "loud".into())]);
        window.save_plugin_config_form("kit", &form, &Default::default()).unwrap();
        assert_eq!(mercury_engine::plugins::config(&work, "kit")["volume"], "loud");
        // The default profile's home is the library root: nothing retires it, and a first run creates it.
        let default = Library::open(dir.path()).unwrap();
        default.set_profile_soul("default", "root persona", None).unwrap();
        assert_eq!(default.profile_soul("default").unwrap(), "root persona");
        assert!(default.identity().is_none() && window.identity().is_some());
    }

    #[test]
    fn opening_a_retired_profile_does_not_create_it_again() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let work = library.create_profile("work").unwrap().path;
        library.delete_profile("work").unwrap();
        let error = Library::open(&work).expect_err("a retired profile is not recreated by an open");
        assert!(format!("{error:#}").contains("no longer exists"), "{error:#}");
        assert!(!work.exists(), "an open must not put a retired profile back in the registry");
        // A named folder no registry manages (a first run pointed straight at one) still opens.
        let loose = dir.path().join("elsewhere/profiles/agent");
        Library::open(&loose).unwrap();
        assert!(loose.is_dir());
    }
}
