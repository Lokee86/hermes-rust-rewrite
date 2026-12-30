use super::*;

fn checks() -> usize { DIRECTORY_CHECKS.with(|count| count.get()) }
fn reset(library: &Library) {
    reset_catalog_read_count(library.root());
    DIRECTORY_CHECKS.with(|count| count.set(0));
}
fn seeded(root: &Path, count: usize) -> Library {
    let library = Library::open(root).unwrap();
    library.with_catalog(true, |catalog| {
        for index in 0..count {
            let mut row = library.new_record(None, Some(&format!("Chat {index}")), SessionSource::Native);
            row.last_active = Some(now());
            fs::create_dir(root.join("sessions").join(&row.id))?;
            catalog.sessions.push(row);
        }
        Ok(())
    }).unwrap();
    library
}

#[test]
fn routine_probe_stays_bounded_on_a_large_unchanged_profile() {
    let temp = tempfile::tempdir().unwrap();
    let library = seeded(temp.path(), 256);
    reset(&library);
    let mut validated = None;
    library.probe_storage(&mut validated).unwrap();
    assert_eq!((catalog_read_count(library.root()), checks()), (1, 256), "the first sample validates the catalog and every chat directory");
    assert!(validated.is_some());
    reset(&library);
    library.probe_storage(&mut validated).unwrap();
    assert_eq!((catalog_read_count(library.root()), checks()), (0, 0), "an unchanged store needs no catalog load or directory checks");
    assert!(validated.is_some(), "a successful routine sample keeps the validation");
}

#[test]
fn a_catalog_change_between_samples_revalidates_once() {
    let temp = tempfile::tempdir().unwrap();
    let library = Library::open(temp.path()).unwrap();
    for title in ["One", "Two", "Three"] {
        library.create_session(None, Some(title)).unwrap();
    }
    let mut validated = None;
    library.probe_storage(&mut validated).unwrap();
    reset(&library);
    let other = Library::open(temp.path()).unwrap();
    other.create_session(None, Some("Four")).unwrap();
    reset(&library);
    library.probe_storage(&mut validated).unwrap();
    assert_eq!((catalog_read_count(library.root()), checks()), (1, 4), "a catalog change from another handle loads the catalog once");
    reset(&library);
    library.probe_storage(&mut validated).unwrap();
    assert_eq!((catalog_read_count(library.root()), checks()), (0, 0));
}

#[test]
fn a_directory_change_between_samples_revalidates_and_reports_a_missing_chat() {
    let temp = tempfile::tempdir().unwrap();
    let library = Library::open(temp.path()).unwrap();
    let victim = library.create_session(None, Some("Victim")).unwrap();
    let healthy = library.create_session(None, Some("Healthy")).unwrap();
    let mut validated = None;
    library.probe_storage(&mut validated).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(60));
    fs::remove_dir(&victim.directory).unwrap();
    reset(&library);
    library.probe_storage(&mut validated).unwrap();
    assert_eq!((catalog_read_count(library.root()), checks()), (1, 2), "a removed chat directory revalidates the store");
    reset(&library);
    library.probe_storage(&mut validated).unwrap();
    assert_eq!((catalog_read_count(library.root()), checks()), (0, 0));
    let snapshot = library.catalog_snapshot().unwrap();
    assert!(snapshot.session(&victim.id).is_none(), "the damaged chat stays reported as unavailable");
    assert!(snapshot.session(&healthy.id).is_some());
    std::thread::sleep(std::time::Duration::from_millis(60));
    fs::create_dir(temp.path().join("sessions").join("unlisted")).unwrap();
    reset(&library);
    library.probe_storage(&mut validated).unwrap();
    assert_eq!((catalog_read_count(library.root()), checks()), (1, 2), "an extra chat directory revalidates the store");
}

#[test]
fn an_unreadable_store_fails_and_repairs_with_a_fresh_validation() {
    let temp = tempfile::tempdir().unwrap();
    let library = Library::open(temp.path()).unwrap();
    library.create_session(None, Some("Chat")).unwrap();
    let sessions = temp.path().join("sessions");
    let parked = temp.path().join("sessions.parked");
    let mut validated = None;
    library.probe_storage(&mut validated).unwrap();

    fs::rename(&sessions, &parked).unwrap();
    fs::write(&sessions, b"not a directory").unwrap();
    assert!(library.probe_storage(&mut validated).is_err(), "a sessions path that is a file is unreadable");
    assert!(validated.is_none(), "a failed probe drops the validated mark");
    fs::remove_file(&sessions).unwrap();
    fs::rename(&parked, &sessions).unwrap();
    reset(&library);
    library.probe_storage(&mut validated).unwrap();
    assert_eq!((catalog_read_count(library.root()), checks()), (1, 1), "repair requires a fresh catalog validation");

    let lock = temp.path().join("library.lock");
    fs::remove_file(&lock).unwrap();
    fs::create_dir(&lock).unwrap();
    assert!(library.probe_storage(&mut validated).is_err(), "an unusable lock path is unreadable");
    assert!(validated.is_none());
    fs::remove_dir(&lock).unwrap();
    fs::write(&lock, b"").unwrap();
    reset(&library);
    library.probe_storage(&mut validated).unwrap();
    assert_eq!((catalog_read_count(library.root()), checks()), (1, 1));

    let original = fs::metadata(&lock).unwrap().permissions();
    let mut readonly = original.clone();
    readonly.set_readonly(true);
    fs::set_permissions(&lock, readonly).unwrap();
    assert!(library.probe_storage(&mut validated).is_err(), "a read-only lock file needs write access");
    assert!(validated.is_none());
    fs::set_permissions(&lock, original).unwrap();
    reset(&library);
    library.probe_storage(&mut validated).unwrap();
    assert_eq!((catalog_read_count(library.root()), checks()), (1, 1));

    let db = temp.path().join("mercury.db");
    let saved = temp.path().join("mercury.saved");
    fs::rename(&db, &saved).unwrap();
    assert!(library.probe_storage(&mut validated).is_err(), "a missing catalog database is unreadable");
    assert!(validated.is_none());
    fs::create_dir(&db).unwrap();
    assert!(library.probe_storage(&mut validated).is_err(), "a directory at the database path is unreadable");
    fs::remove_dir(&db).unwrap();
    fs::rename(&saved, &db).unwrap();
    reset(&library);
    library.probe_storage(&mut validated).unwrap();
    assert_eq!((catalog_read_count(library.root()), checks()), (1, 1));

    fs::remove_file(&lock).unwrap();
    reset(&library);
    library.probe_storage(&mut validated).unwrap();
    assert!(lock.is_file(), "a missing lock file is recreated by the probe");
    assert_eq!(catalog_read_count(library.root()), 0, "an unchanged store with a recreated lock file keeps its validation");
}

#[test]
fn only_a_missing_wal_counts_as_absent() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("mercury.db-wal");
    assert_eq!(wal_stamp(&path).unwrap(), None);
    fs::write(&path, b"wal").unwrap();
    assert_eq!(wal_stamp(&path).unwrap().unwrap().0, 3);
    let error = wal_stamp(Path::new("invalid\0wal")).unwrap_err();
    assert_eq!(error.downcast_ref::<std::io::Error>().unwrap().kind(), std::io::ErrorKind::InvalidInput);
}

#[test]
fn a_wal_edit_without_a_revision_bump_invalidates_readiness() {
    let temp = tempfile::tempdir().unwrap();
    let library = seeded(temp.path(), 1);
    let db = rusqlite::Connection::open(temp.path().join("mercury.db")).unwrap();
    db.execute_batch("PRAGMA wal_autocheckpoint = 0").unwrap();
    let mut validated = None;
    library.probe_storage(&mut validated).unwrap();
    let revision = library.catalog_revision().unwrap();
    let body: String = db.query_row("SELECT body FROM records WHERE document = 'catalog' AND kind = 'session'", [], |row| row.get(0)).unwrap();
    assert_eq!(db.execute("UPDATE records SET body = '{' WHERE document = 'catalog' AND kind = 'session'", []).unwrap(), 1);
    assert_eq!(library.catalog_revision(), Some(revision));
    assert!(library.probe_storage(&mut validated).is_err());
    assert!(validated.is_none());
    db.execute("UPDATE records SET body = ?1 WHERE document = 'catalog' AND kind = 'session'", [body]).unwrap();
    library.probe_storage(&mut validated).unwrap();
    reset(&library);
    library.probe_storage(&mut validated).unwrap();
    assert_eq!((catalog_read_count(library.root()), checks()), (0, 0));
}

#[test]
fn a_damaged_catalog_is_refused_and_recovered_after_repair() {
    let temp = tempfile::tempdir().unwrap();
    let library = Library::open(temp.path()).unwrap();
    library.create_session(None, Some("Chat")).unwrap();
    let mut validated = None;
    library.probe_storage(&mut validated).unwrap();
    let database = rusqlite::Connection::open(temp.path().join("mercury.db")).unwrap();
    let body: String = database.query_row("SELECT body FROM documents WHERE name = 'catalog'", [], |row| row.get(0)).unwrap();
    database.execute("UPDATE documents SET body = '{', revision = revision + 1 WHERE name = 'catalog'", []).unwrap();
    assert!(library.probe_storage(&mut validated).is_err(), "a damaged catalog is unreadable");
    assert!(validated.is_none());
    database.execute("UPDATE documents SET body = ?1, revision = revision + 1 WHERE name = 'catalog'", [&body]).unwrap();
    drop(database);
    reset(&library);
    library.probe_storage(&mut validated).unwrap();
    assert_eq!((catalog_read_count(library.root()), checks()), (1, 1), "repair validates the catalog again");

    let database = rusqlite::Connection::open(temp.path().join("mercury.db")).unwrap();
    database.execute("DELETE FROM documents WHERE name = 'catalog'", []).unwrap();
    drop(database);
    assert!(library.probe_storage(&mut validated).is_err(), "a missing catalog document is unreadable");
    assert!(validated.is_none());
}

#[test]
#[ignore = "manual readiness store probe benchmark"]
fn measure_readiness_store_probe() {
    use std::time::Instant;
    for count in [1usize, 100, 500] {
        let temp = tempfile::tempdir().unwrap();
        let library = seeded(temp.path(), count);
        reset(&library);
        let started = Instant::now();
        library.holding_catalog(|| Ok(())).unwrap();
        let lock_us = started.elapsed().as_micros();
        reset(&library);
        let started = Instant::now();
        library.projects().unwrap();
        let projects_us = started.elapsed().as_micros();
        let projects_counts = (catalog_read_count(library.root()), checks());
        reset(&library);
        let mut validated = None;
        let started = Instant::now();
        library.probe_storage(&mut validated).unwrap();
        let first_us = started.elapsed().as_micros();
        let first_counts = (catalog_read_count(library.root()), checks());
        reset(&library);
        let started = Instant::now();
        library.probe_storage(&mut validated).unwrap();
        let routine_us = started.elapsed().as_micros();
        let routine_counts = (catalog_read_count(library.root()), checks());
        eprintln!("sessions={count} lock={lock_us}us projects={projects_us}us first={first_us}us routine={routine_us}us projects_reads_checks={projects_counts:?} first_reads_checks={first_counts:?} routine_reads_checks={routine_counts:?}");
    }
}
