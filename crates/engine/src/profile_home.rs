//! Who a named profile's folder is.
//!
//! A window, a plugin or a queued save can still hold `<registry>/profiles/<name>` after that
//! profile was deleted or renamed elsewhere. Creating the folder again would put a retired profile
//! back in the registry, and writing into a folder that has since taken the name would edit a
//! different agent's data. So every named profile carries one random id: a writer
//! reads the id when it opens the profile and hands it back when it saves, and the save refuses a
//! home that is missing or records another id. The default profile has no record -- its home is the
//! library root, which nothing retires.
use anyhow::{Context, Result, bail, ensure};
use std::path::Path;

/// The record in a named profile's home: `{"id":"<32 hex>"}`.
pub const IDENTITY_FILE: &str = "mercury-profile-identity.json";
const ID_BYTES: usize = 16;

/// Whether `home` names a profile folder: `<registry>/profiles/<name>`.
pub fn is_named_home(home: &Path) -> bool {
    home.parent().and_then(Path::file_name).is_some_and(|parent| parent == "profiles")
        && home.file_name().and_then(|name| name.to_str()).is_some_and(|name| name != "default" && !name.starts_with('.'))
}

/// The id `home` recorded, or `None` for a profile that predates identity records.
pub fn identity(home: &Path) -> Result<Option<String>> {
    let path = home.join(IDENTITY_FILE);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("Could not read {}", path.display())),
    };
    let record: serde_json::Value = serde_json::from_slice(&bytes).with_context(|| format!("Could not read {}", path.display()))?;
    let id = record.get("id").and_then(serde_json::Value::as_str).filter(|id| !id.is_empty())
        .with_context(|| format!("{} holds no profile id", path.display()))?;
    Ok(Some(id.to_owned()))
}

/// Record a fresh id for the profile at `home`, replacing one an archive carried. Creation and import
/// use this so a profile created under a used name, or restored from an archive, is a new profile.
pub fn write_identity(home: &Path) -> Result<String> {
    ensure!(home.is_dir(), "Profile home does not exist: {}", home.display());
    let id = new_id()?;
    let file = tempfile::NamedTempFile::new_in(home)?;
    serde_json::to_writer(file.as_file(), &serde_json::json!({ "id": id }))?;
    file.persist(home.join(IDENTITY_FILE)).with_context(|| format!("Could not record an identity for {}", home.display()))?;
    Ok(id)
}

/// The id `home` records, minting the first one for a profile that predates identity records.
pub fn ensure_identity(home: &Path) -> Result<String> {
    if let Some(id) = identity(home)? { return Ok(id) }
    mint_identity(home)
}

/// Mint and record an id, or read the one a concurrent writer recorded first: `persist_noclobber`
/// lets exactly one write land, so both callers agree on the id.
fn mint_identity(home: &Path) -> Result<String> {
    ensure!(home.is_dir(), "Profile home does not exist: {}", home.display());
    let id = new_id()?;
    let file = tempfile::NamedTempFile::new_in(home)?;
    serde_json::to_writer(file.as_file(), &serde_json::json!({ "id": id }))?;
    match file.persist_noclobber(home.join(IDENTITY_FILE)) {
        Ok(_) => Ok(id),
        Err(error) => match error.error.kind() {
            std::io::ErrorKind::AlreadyExists => {
                identity(home)?.with_context(|| format!("Could not record an identity for {}", home.display()))
            }
            _ => Err(error.error).with_context(|| format!("Could not record an identity for {}", home.display())),
        },
    }
}

fn new_id() -> Result<String> {
    use ring::rand::SecureRandom;
    let mut bytes = [0u8; ID_BYTES];
    ring::rand::SystemRandom::new().fill(&mut bytes).map_err(|_| anyhow::anyhow!("Could not generate a profile id"))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Refuse a save into a profile that is gone, or into a folder that took a name this caller had
/// already opened. Both answer with what the caller has to do about it: reopen the profile.
pub fn ensure_live(home: &Path, expected: Option<&str>) -> Result<()> {
    if !is_named_home(home) { return Ok(()) }
    let name = home.file_name().and_then(|name| name.to_str()).unwrap_or("profile");
    if !home.is_dir() {
        bail!("Profile '{name}' no longer exists; reopen the profile before saving to it");
    }
    if let Some(expected) = expected {
        let current = identity(home)?;
        ensure!(
            current.as_deref() == Some(expected),
            "Profile '{name}' was deleted and created again; reopen the profile before saving to it"
        );
    }
    Ok(())
}

/// A held registry lock. It unlocks before closing: a program being started at that moment shares
/// the open file until it runs, so closing alone can leave the registry locked after the holder is done.
#[derive(Debug)]
pub struct RegistryLock(pub(crate) std::fs::File);

impl Drop for RegistryLock {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.0);
    }
}

/// Plugin runtimes share the registry's write fence with the profile manager.
pub fn lock_registry(registry: &Path) -> Result<RegistryLock> {
    use std::fs;
    let path = registry.join("profiles.lock");
    if let Ok(metadata) = fs::symlink_metadata(&path) {
        ensure!(metadata.file_type().is_file(), "Profile lock must be a regular file");
    }
    let lock = fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(path)?;
    fs2::FileExt::lock_exclusive(&lock)?;
    Ok(RegistryLock(lock))
}

/// The registry keeps a record outside a home until deletion finishes.
pub const DELETE_RECORD_PREFIX: &str = "profile-delete-";

/// Bot deletion is recorded in the roster before its home moves out of the registry.
pub fn check_bot_deletion(registry: &Path, name: &str) -> Result<()> {
    #[derive(serde::Deserialize)]
    struct Roster {
        #[serde(default)]
        profile_deletions: std::collections::BTreeMap<String, String>,
    }
    let bytes = match std::fs::read(registry.join("bots.json")) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let roster: Roster = serde_json::from_slice(&bytes).context("Could not read the bot roster")?;
    ensure!(!roster.profile_deletions.contains_key(name), "Retry deleting this bot before opening it");
    Ok(())
}

/// Lock ancestors from the outside in. An open has no prior ID, but still
/// requires an existing home. Writers must supply the ID they opened.
pub fn lock_named_registries(root: &Path, expected: Option<&str>) -> Result<Vec<RegistryLock>> {
    let homes: Vec<_> = root.ancestors().step_by(2).take_while(|home| is_named_home(home)).collect();
    let mut locks = Vec::with_capacity(homes.len());
    for home in homes.into_iter().rev() {
        let registry = home.parent().and_then(Path::parent).context("Missing profile registry")?;
        locks.push(lock_registry(registry)?);
        // Check under each lock, before creating a lock in the next registry
        // and again once the innermost registry is stable.
        ensure_live(root, expected)?;
        let name = home.file_name().and_then(|n| n.to_str()).context("Missing profile name")?;
        let marker = registry.join(format!("{DELETE_RECORD_PREFIX}{name}"));
        ensure!(
            matches!(std::fs::symlink_metadata(marker), Err(error) if error.kind() == std::io::ErrorKind::NotFound),
            "Profile deletion is pending"
        );
        check_bot_deletion(registry, name)?;
    }
    Ok(locks)
}

/// A queued edit must keep the handle that was opened, even across a network
/// request. Each local write borrows the handle and takes a fresh registry lock.
pub trait ProfileTarget {
    fn lock_for_write(&self) -> Result<ProfileWrite<'_>>;
}

/// Keep the registry locked from the identity check through the local commit.
pub struct ProfileWrite<'a> {
    pub(crate) root: &'a Path,
    pub(crate) identity: Option<&'a str>,
    _registries: Vec<RegistryLock>,
}

impl<'a> ProfileWrite<'a> {
    /// A bot can live under a named profile. Lock from the outermost registry
    /// inward, so moving any parent waits until the local write has finished.
    pub fn named(root: &'a Path, identity: Option<&'a str>) -> Result<Self> {
        ensure!(is_named_home(root) && identity.is_some(), "Reopen the named profile before saving");
        let locks = lock_named_registries(root, identity)?;
        Ok(Self { root, identity, _registries: locks })
    }

    pub fn locked(root: &'a Path, identity: Option<&'a str>, registry: RegistryLock) -> Result<Self> {
        ensure_live(root, identity)?;
        ensure!(!is_named_home(root) || identity.is_some(), "Reopen the named profile before saving");
        Ok(Self { root, identity, _registries: vec![registry] })
    }
}

// Standalone engine users and the default profile have no retireable name.
// A bare path cannot tell an old profile from one that has since taken its name.
impl ProfileTarget for Path {
    fn lock_for_write(&self) -> Result<ProfileWrite<'_>> {
        ensure!(!is_named_home(self), "Use the opened profile when saving to a named home");
        Ok(ProfileWrite { root: self, identity: None, _registries: Vec::new() })
    }
}

impl ProfileTarget for std::path::PathBuf {
    fn lock_for_write(&self) -> Result<ProfileWrite<'_>> {
        self.as_path().lock_for_write()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_folder_under_profiles_names_a_profile() {
        assert!(is_named_home(Path::new("/store/profiles/work")));
        assert!(!is_named_home(Path::new("/store/profiles-root/work")), "the parent has to be named profiles");
        assert!(!is_named_home(Path::new("/store/work")), "the library root is the default profile");
        assert!(!is_named_home(Path::new("/store/profiles/.import-abc")), "a staging folder is not a profile");
        assert!(!is_named_home(Path::new("/store/profiles/.deleted")), "the retirement folder is not a profile");
    }

    #[test]
    fn an_identity_is_minted_once_and_read_back() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("profiles/work");
        std::fs::create_dir_all(&home).unwrap();
        assert_eq!(identity(&home).unwrap(), None, "a folder without the record has no id");
        let minted = ensure_identity(&home).unwrap();
        assert_eq!(minted.len(), ID_BYTES * 2);
        assert_eq!(identity(&home).unwrap().as_deref(), Some(minted.as_str()));
        assert_eq!(ensure_identity(&home).unwrap(), minted, "a recorded id is kept");
        let replaced = write_identity(&home).unwrap();
        assert_ne!(replaced, minted, "creation records a new profile, not the archive's");
        assert_eq!(identity(&home).unwrap().as_deref(), Some(replaced.as_str()));
    }

    #[test]
    fn an_identity_read_error_is_not_treated_as_a_missing_record() {
        let temp = tempfile::tempdir().unwrap();
        let record = temp.path().join(IDENTITY_FILE);
        std::fs::create_dir(&record).unwrap();
        let error = identity(temp.path()).unwrap_err();
        assert_eq!(error.to_string(), format!("Could not read {}", record.display()));
        let cause = error.downcast_ref::<std::io::Error>().unwrap();
        assert_ne!(cause.kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn a_concurrent_mint_reads_the_id_that_landed() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("profiles/work");
        std::fs::create_dir_all(&home).unwrap();
        let landed = write_identity(&home).unwrap();
        // The loser of a mint race skipped its own read and lost `persist_noclobber`.
        assert_eq!(mint_identity(&home).unwrap(), landed);
    }

    #[test]
    fn a_home_without_a_readable_id_is_reported() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("profiles/work");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join(IDENTITY_FILE), "{\"name\":\"work\"}").unwrap();
        let error = identity(&home).unwrap_err();
        assert!(format!("{error:#}").contains("holds no profile id"), "{error:#}");
        std::fs::write(home.join(IDENTITY_FILE), "{\"id\":\"\"}").unwrap();
        assert!(identity(&home).is_err(), "an empty id is not an identity");
        std::fs::write(home.join(IDENTITY_FILE), "not json").unwrap();
        assert!(identity(&home).is_err());
        // A record that cannot be read at all is reported, not treated as an absent record.
        std::fs::remove_file(home.join(IDENTITY_FILE)).unwrap();
        std::fs::create_dir(home.join(IDENTITY_FILE)).unwrap();
        assert!(identity(&home).is_err(), "an unreadable record is not a profile without one");
    }

    #[test]
    fn a_missing_named_home_records_nothing() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("profiles/work");
        assert!(ensure_identity(&home).is_err() && !home.exists(), "minting never creates a profile");
        assert!(write_identity(&home).is_err() && !home.exists());
    }

    #[test]
    fn a_stale_bot_writer_leaves_no_lock_in_the_replacement_registry() {
        let store = tempfile::tempdir().unwrap();
        let parent = store.path().join("profiles/team");
        let bot = parent.join("profiles/worker");
        std::fs::create_dir_all(&bot).unwrap();
        let old = write_identity(&bot).unwrap();
        let current = write_identity(&bot).unwrap();
        assert!(ProfileWrite::named(&bot, Some(&old)).is_err());
        assert!(!parent.join("profiles.lock").exists());
        ProfileWrite::named(&bot, Some(&current)).unwrap();
    }

    /// A named profile, its registry's lock, and a copy of the lock's open file. The copy stands in for
    /// a program that another thread is starting, which shares the file until it runs.
    fn locked_while_a_program_starts(store: &Path) -> (std::path::PathBuf, String, RegistryLock, std::fs::File) {
        let home = store.join("profiles/work");
        std::fs::create_dir_all(&home).unwrap();
        let id = write_identity(&home).unwrap();
        let registry = lock_registry(store).unwrap();
        let starting = registry.0.try_clone().unwrap();
        (home, id, registry, starting)
    }

    fn try_registry(store: &Path) -> std::result::Result<(), std::fs::TryLockError> {
        let file = std::fs::File::options().read(true).write(true).open(store.join("profiles.lock")).unwrap();
        file.try_lock().map(|()| file.unlock().unwrap())
    }

    #[test]
    fn a_finished_write_frees_the_registry_while_a_program_starts() {
        let store = tempfile::tempdir().unwrap();
        let (home, id, registry, _starting) = locked_while_a_program_starts(store.path());
        let write = ProfileWrite::locked(&home, Some(&id), registry).unwrap();
        assert!(try_registry(store.path()).is_err(), "the write holds the registry until it is dropped");
        drop(write);
        try_registry(store.path()).expect("a finished write must free the registry at once");
    }

    #[test]
    fn a_refused_write_frees_the_registry_while_a_program_starts() {
        let store = tempfile::tempdir().unwrap();
        let (home, _, registry, _starting) = locked_while_a_program_starts(store.path());
        assert!(ProfileWrite::locked(&home, Some("another-id"), registry).is_err());
        try_registry(store.path()).expect("a refused write must free the registry at once");
    }

    #[test]
    fn bot_writes_require_a_readable_roster_without_a_pending_deletion() {
        let store = tempfile::tempdir().unwrap();
        let home = store.path().join("profiles/worker");
        std::fs::create_dir_all(&home).unwrap();
        let id = write_identity(&home).unwrap();
        let roster = store.path().join("bots.json");
        std::fs::write(&roster, br#"{"profile_deletions":{"other":"owner"}}"#).unwrap();
        ProfileWrite::named(&home, Some(&id)).unwrap();
        std::fs::write(&roster, br#"{"profile_deletions":{"worker":"owner"}}"#).unwrap();
        assert!(ProfileWrite::named(&home, Some(&id)).is_err());
        std::fs::remove_file(&roster).unwrap();
        std::fs::create_dir(&roster).unwrap();
        assert!(ProfileWrite::named(&home, Some(&id)).is_err());
    }

    #[test]
    fn a_save_is_refused_for_a_missing_or_replaced_profile() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("profiles/work");
        std::fs::create_dir_all(&home).unwrap();
        let id = ensure_identity(&home).unwrap();
        ensure_live(&home, Some(&id)).unwrap();
        ensure_live(&home, None).unwrap();
        assert!(format!("{:#}", ensure_live(&home, Some("another-id")).unwrap_err()).contains("created again"));
        // A profile that lost its record is not the profile the caller opened.
        std::fs::remove_file(home.join(IDENTITY_FILE)).unwrap();
        assert!(ensure_live(&home, Some(&id)).is_err(), "an unrecorded id cannot be the one that was opened");
        ensure_live(&home, None).unwrap();
        std::fs::remove_dir(&home).unwrap();
        let error = ensure_live(&home, Some(&id)).unwrap_err();
        assert!(format!("{error:#}").contains("no longer exists"), "{error:#}");
        assert!(!home.exists(), "a refused save creates nothing");
        // The library root is the default profile: nothing retires it, and a first run creates it.
        ensure_live(temp.path(), Some("anything")).unwrap();
    }
}
