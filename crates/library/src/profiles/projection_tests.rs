use super::*;

/// The projection this app writes, naming one folder, as the memory host reads it.
pub(super) fn owned_projection(home: &Path, owner: impl AsRef<Path>) {
    let db = rusqlite::Connection::open(home.join("state.db")).unwrap();
    db.execute_batch(&format!("PRAGMA application_id={PROJECTION_APPLICATION_ID}; PRAGMA user_version={PROJECTION_VERSION}; CREATE TABLE projection_owner (home TEXT NOT NULL);")).unwrap();
    db.execute("INSERT INTO projection_owner VALUES (?1)", [owner.as_ref().to_string_lossy()]).unwrap();
}
pub(super) fn claimed(home: &Path) -> String {
    rusqlite::Connection::open(home.join("state.db")).unwrap().query_row("SELECT home FROM projection_owner", [], |row| row.get(0)).unwrap()
}

#[test]
fn staged_projection_must_belong_to_the_source_before_rebinding() {
    let stage = tempfile::tempdir().unwrap();
    let old = stage.path().join("old");
    let new = stage.path().join("new");
    relocate_projection(stage.path(), &old, &new).unwrap();
    assert!(!stage.path().join("state.db").exists());

    owned_projection(stage.path(), ordinary(&old));
    assert!(relocate_projection(stage.path(), &new, &old).is_err());
    assert_eq!(claimed(stage.path()), ordinary(&old).to_string_lossy());
    relocate_projection(stage.path(), &old, &new).unwrap();
    assert_eq!(claimed(stage.path()), ordinary(&new).to_string_lossy());
}

fn rename_journal_alias_preserves_its_target(alias: impl FnOnce(&Path, &Path) -> std::io::Result<()>) {
    let temp = tempfile::tempdir().unwrap();
    let library = Library::open(temp.path().join("registry")).unwrap();
    let source = library.create_profile("work").unwrap();
    owned_projection(&source.path, ordinary(&source.path));
    let outside = temp.path().join("operator-settings.json");
    let original = b"operator-owned configuration";
    fs::write(&outside, original).unwrap();
    let journal = rename_record_path(library.root());
    alias(&outside, &journal).unwrap();

    library.rename_profile("work", "office").unwrap();

    assert_eq!(fs::read(&outside).unwrap(), original, "publishing a journal must leave an alias target intact");
    assert!(!source.path.exists());
    let destination = library.profile_path("office").unwrap();
    assert!(destination.is_dir());
    assert_eq!(claimed(&destination), ordinary(&destination).to_string_lossy());
    assert!(!journal.exists(), "the successful rename finished its own journal");
}

#[test]
fn a_profile_rename_never_writes_through_a_hard_linked_journal() {
    rename_journal_alias_preserves_its_target(|target, journal| fs::hard_link(target, journal));
}

#[cfg(unix)]
#[test]
fn a_profile_rename_never_writes_through_a_symlinked_journal() {
    rename_journal_alias_preserves_its_target(|target, journal| std::os::unix::fs::symlink(target, journal));
}

#[test]
fn a_refused_rename_journal_leaves_the_profile_and_projection_in_place() {
    let temp = tempfile::tempdir().unwrap();
    let library = Library::open(temp.path()).unwrap();
    let source = library.create_profile("work").unwrap();
    owned_projection(&source.path, ordinary(&source.path));
    let journal = rename_record_path(library.root());
    fs::create_dir(&journal).unwrap();
    fs::write(journal.join("keep.txt"), "keep this entry").unwrap();

    let error = library.rename_profile("work", "office").unwrap_err();

    assert!(error.to_string().contains("Could not record the profile rename"));
    assert!(source.path.is_dir());
    assert!(!library.profile_path("office").unwrap().exists());
    assert_eq!(claimed(&source.path), ordinary(&source.path).to_string_lossy());
    assert_eq!(fs::read_to_string(journal.join("keep.txt")).unwrap(), "keep this entry");
    assert!(library.create_profile("other").unwrap().path.is_dir(), "another profile remains usable");
}
