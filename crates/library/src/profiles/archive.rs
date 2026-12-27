//! Ownership evidence for the private workspaces carried by named-profile archives.
use crate::native_backup::sha256;
use anyhow::{Context, Result};
use mercury_engine::db::{self, Document};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    io::Write as _,
    path::{Path, PathBuf},
};

const WORKSPACES: &str = "profile-export-workspaces";

// Restart receipts identify the gateway installation and its local profile path.
pub(super) const RESTART_FILES: [&str; 4] = [
    "gateway-restarts.sqlite3",
    "gateway-restarts.sqlite3-journal",
    "gateway-restarts.sqlite3-wal",
    "gateway-restarts.sqlite3-shm",
];

fn device_state(name: &std::ffi::OsStr) -> bool {
    [
        "mercury-handoffs",
        "mercury-handoff.lock",
        "desktop-running.json",
        "desktop-recovery.json",
        ".mercury-prompt-recall",
        ".mercury-prompt-recall.lock",
    ]
    .iter()
    .any(|local| name.eq_ignore_ascii_case(local))
        || RESTART_FILES.iter().any(|local| name == *local)
}

/// Mirror the profile registries visited during restore. Never drop a project
/// file just because it shares a name with a device-local file.
pub(super) fn device_entry(member: &Path) -> bool {
    fn profile_root(path: &Path) -> bool {
        path.as_os_str().is_empty()
            || (mercury_engine::profile_home::is_named_home(path)
                && path.ancestors().nth(2).is_some_and(profile_root))
    }
    member.file_name().is_some_and(device_state) && member.parent().is_some_and(profile_root)
}

/// Old archives may carry queued links or opt-in state from another device.
pub(super) fn remove_device_state(home: &Path, top_level: bool) -> Result<()> {
    for entry in fs::read_dir(home)? {
        let entry = entry?;
        let name = entry.file_name();
        if device_state(&name) || (top_level && super::is_migration_store(&name)) {
            if entry.file_type()?.is_dir() {
                fs::remove_dir_all(entry.path())?;
            } else {
                fs::remove_file(entry.path())?;
            }
        }
    }
    Ok(())
}

/// Run after link checks, before publishing. Only follow profile registries,
/// never a workspace that happens to contain an identity file.
pub(super) fn renew_nested_identities(home: &Path) -> Result<()> {
    use mercury_engine::profile_home::{IDENTITY_FILE, is_named_home, write_identity};
    let profiles = match fs::read_dir(home.join("profiles")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    for entry in profiles {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() && is_named_home(&path) {
            remove_device_state(&path, false)?;
            // Legacy bots get their first ID only after the roster and ownership checks.
            if path.join(IDENTITY_FILE).try_exists()? { write_identity(&path)?; }
            renew_nested_identities(&path)?;
        }
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
struct WorkspaceBinding {
    private_path_sha256: String,
}

fn private_workspace_binding(profile: &Path, id: &str) -> Option<WorkspaceBinding> {
    let workspace = profile.join("sessions").join(id).join("workspace");
    Some(WorkspaceBinding {
        private_path_sha256: sha256(workspace.to_str()?.as_bytes()),
    })
}

pub(super) struct DatabaseCopy(PathBuf);

impl Drop for DatabaseCopy {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub(super) fn snapshot(profile: &Path, copy: &Path) -> Result<DatabaseCopy> {
    let cleanup = DatabaseCopy(copy.to_owned());
    let _ = fs::remove_file(copy);
    if db::snapshot(profile, copy)? {
        record_workspaces(profile, copy)?;
    }
    Ok(cleanup)
}

/// Save a digest of each session's owned default path, independently of its current settings.
/// The evidence lives in the exported database copy, leaving the running profile untouched.
fn record_workspaces(profile: &Path, copy: &Path) -> Result<()> {
    let profile = fs::canonicalize(profile)?;
    let mut records = Vec::new();
    let sessions = match fs::read_dir(profile.join("sessions")) {
        Ok(sessions) => Some(sessions),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    for entry in sessions.into_iter().flatten() {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let Some(id) = name.to_str().filter(|id| crate::safe_id(id)) else {
            continue;
        };
        let Some(binding) = private_workspace_binding(&profile, id) else {
            continue;
        };
        records.push((
            "session".into(),
            id.into(),
            serde_json::to_string(&binding)?,
        ));
    }
    let mut database = rusqlite::Connection::open(copy)?;
    let previous = db::read_document(&mut database, WORKSPACES)?;
    db::write_document(
        &mut database,
        WORKSPACES,
        previous.as_ref(),
        &Document {
            body: json!({"version": 1}).to_string(),
            records,
        },
    )
}

pub(super) fn restore_workspaces(unpacked: &Path, destination: &Path) -> Result<()> {
    let Some(mut database) = db::open_existing(unpacked)? else {
        return Ok(());
    };
    let document = db::read_document(&mut database, WORKSPACES)?;
    drop(database);
    // A suffix alone cannot distinguish an owned workspace from an explicitly selected external
    // folder. Older archives without usable evidence retain their existing path behavior.
    let Some(document) = document.filter(|document| {
        serde_json::from_str::<Value>(&document.body).is_ok_and(|header| header["version"] == 1)
    }) else {
        return Ok(());
    };
    let destination = fs::canonicalize(destination.parent().context("Invalid profile folder")?)?
        .join(destination.file_name().context("Invalid profile folder")?);
    for (kind, id, body) in document.records {
        if kind != "session" || !crate::safe_id(&id) {
            continue;
        }
        let Ok(binding) = serde_json::from_str::<WorkspaceBinding>(&body) else {
            continue;
        };
        let directory = unpacked.join("sessions").join(&id);
        let path = directory.join("gateway.json");
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        let Ok(mut settings) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        let fields: Vec<_> = ["/cwd", "/shell_policy/cwd"]
            .into_iter()
            .filter(|field| {
                settings
                    .pointer(field)
                    .and_then(Value::as_str)
                    .is_some_and(|path| sha256(path.as_bytes()) == binding.private_path_sha256)
            })
            .collect();
        if fields.is_empty() {
            continue;
        }
        let workspace =
            serde_json::to_value(destination.join("sessions").join(&id).join("workspace"))?;
        for field in fields {
            if let Some(value) = settings.pointer_mut(field) {
                *value = workspace.clone();
            }
        }
        let mut temporary = tempfile::NamedTempFile::new_in(&directory)?;
        serde_json::to_writer_pretty(&mut temporary, &settings)?;
        temporary.write_all(b"\n")?;
        temporary.as_file().sync_all()?;
        temporary
            .persist(&path)
            .context("Could not relocate the restored chat workspace")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Library;

    fn save_settings(directory: &Path, cwd: &Path, shell_cwd: &Path) -> Vec<u8> {
        let bytes = serde_json::to_vec(&json!({
            "cwd": cwd,
            "shell_policy": {"cwd": shell_cwd, "backend": "local"},
            "model": "fixture-model"
        }))
        .unwrap();
        fs::write(directory.join("gateway.json"), &bytes).unwrap();
        bytes
    }

    fn read_settings(directory: &Path) -> Value {
        serde_json::from_slice(&fs::read(directory.join("gateway.json")).unwrap()).unwrap()
    }

    #[test]
    fn mixed_live_and_snapshot_databases_never_publish_a_profile() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path().join("target")).unwrap();
        let profile = dir.path().join("work");
        fs::create_dir(&profile).unwrap();
        drop(db::open(&profile).unwrap());
        db::snapshot(&profile, &profile.join(crate::profiles::EXPORTED_DATABASE)).unwrap();
        let archive = dir.path().join("work.tar.gz");
        let status = std::process::Command::new("tar")
            .arg("-czf").arg(&archive).arg("-C").arg(dir.path()).arg("work")
            .status().unwrap();
        assert!(status.success());
        let error = library.import_profile(&archive).unwrap_err();
        assert!(error.to_string().contains("mixes a database snapshot"), "{error:#}");
        assert!(!library.profile_path("work").unwrap().exists());
    }

    #[test]
    fn an_unreadable_nested_registry_stops_the_restore() {
        let profile = tempfile::tempdir().unwrap();
        fs::write(profile.path().join("profiles"), "invalid registry").unwrap();
        assert!(renew_nested_identities(profile.path()).is_err());
    }

    #[test]
    fn named_profile_archives_relocate_only_proven_private_workspaces() {
        let temporary = tempfile::tempdir().unwrap();
        let source = Library::open(temporary.path().join("source")).unwrap();
        let named = source.create_profile("work").unwrap();
        let profile = Library::open(&named.path).unwrap();
        let private = profile
            .create_session(None, Some("Private workspace"))
            .unwrap();
        let external = profile
            .create_session(None, Some("External workspace"))
            .unwrap();
        let lookalike = profile
            .create_session(None, Some("External lookalike"))
            .unwrap();
        let private_workspace = private.directory.join("workspace");
        let external_workspace = temporary.path().join("external-project");
        let lookalike_workspace = temporary
            .path()
            .join("external-project/sessions")
            .join(&lookalike.id)
            .join("workspace");
        for workspace in [
            &private_workspace,
            &external_workspace,
            &lookalike_workspace,
        ] {
            fs::create_dir_all(workspace).unwrap();
            fs::write(workspace.join("note.txt"), "independent copy").unwrap();
        }
        let original_settings =
            save_settings(&private.directory, &private_workspace, &private_workspace);
        save_settings(&external.directory, &external_workspace, &private_workspace);
        save_settings(
            &lookalike.directory,
            &lookalike_workspace,
            &lookalike_workspace,
        );
        let mut owner = source;
        for hop in ["restored", "restored-again"] {
            let archive = temporary.path().join(format!("{hop}.tar.gz"));
            owner.export_profile("work", &archive).unwrap();
            let target = Library::open(temporary.path().join(hop)).unwrap();
            target.import_profile(&archive).unwrap();
            let restored = Library::open(target.profile_path("work").unwrap()).unwrap();
            let private_chat = restored.session(&private.id).unwrap();
            let expected = private_chat.directory.join("workspace");
            let settings = read_settings(&private_chat.directory);
            assert_eq!(settings["cwd"], json!(expected));
            assert_eq!(settings["shell_policy"]["cwd"], json!(expected));
            assert_eq!(settings["model"], "fixture-model");
            assert_eq!(
                fs::read_to_string(expected.join("note.txt")).unwrap(),
                "independent copy"
            );
            let settings = read_settings(&restored.session(&external.id).unwrap().directory);
            assert_eq!(settings["cwd"], json!(external_workspace));
            // A shell policy that names another session's workspace is not this session's default.
            assert_eq!(settings["shell_policy"]["cwd"], json!(private_workspace));
            let settings = read_settings(&restored.session(&lookalike.id).unwrap().directory);
            assert_eq!(settings["cwd"], json!(lookalike_workspace));
            assert_eq!(settings["shell_policy"]["cwd"], json!(lookalike_workspace));
            assert!(
                private_workspace.is_dir(),
                "the original workspace still exists"
            );
            assert_eq!(
                fs::read(private.directory.join("gateway.json")).unwrap(),
                original_settings
            );
            owner = target;
        }
        let mut source_database = db::open(&named.path).unwrap();
        assert!(
            db::read_document(&mut source_database, WORKSPACES)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn archive_workspace_evidence_survives_edits_without_claiming_external_paths() {
        let temporary = tempfile::tempdir().unwrap();
        let profile = Library::open(temporary.path().join("source")).unwrap();
        let chat = profile
            .create_session(None, Some("Legacy archive"))
            .unwrap();
        let workspace = chat.directory.join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        let original = save_settings(&chat.directory, &workspace, &workspace);
        let destination = temporary.path().join("restored");
        restore_workspaces(profile.root(), &destination).unwrap();
        assert_eq!(
            fs::read(chat.directory.join("gateway.json")).unwrap(),
            original
        );
        let copy = temporary.path().join("snapshot.db");
        db::snapshot(profile.root(), &copy).unwrap();
        record_workspaces(profile.root(), &copy).unwrap();
        let mut exported = rusqlite::Connection::open(copy).unwrap();
        let evidence = db::read_document(&mut exported, WORKSPACES)
            .unwrap()
            .unwrap();
        let mut database = db::open(profile.root()).unwrap();
        db::write_document(&mut database, WORKSPACES, None, &evidence).unwrap();
        drop(database);
        let mut edited = read_settings(&chat.directory);
        edited["model"] = "changed-model".into();
        fs::write(
            chat.directory.join("gateway.json"),
            serde_json::to_vec_pretty(&edited).unwrap(),
        )
        .unwrap();
        restore_workspaces(profile.root(), &destination).unwrap();
        let settings = read_settings(&chat.directory);
        let relocated = fs::canonicalize(temporary.path())
            .unwrap()
            .join("restored")
            .join("sessions")
            .join(&chat.id)
            .join("workspace");
        assert_eq!(settings["model"], "changed-model");
        assert_eq!(settings["cwd"], json!(relocated));
        assert_eq!(settings["shell_policy"]["cwd"], json!(relocated));
        let selected = temporary.path().join("selected-project");
        fs::create_dir(&selected).unwrap();
        save_settings(&chat.directory, &selected, &workspace);
        restore_workspaces(profile.root(), &destination).unwrap();
        let settings = read_settings(&chat.directory);
        assert_eq!(settings["cwd"], json!(selected));
        assert_eq!(settings["shell_policy"]["cwd"], json!(relocated));
    }

    fn exported_evidence(profile: &Library, copy: &Path) -> Document {
        db::snapshot(profile.root(), copy).unwrap();
        record_workspaces(profile.root(), copy).unwrap();
        let mut exported = rusqlite::Connection::open(copy).unwrap();
        db::read_document(&mut exported, WORKSPACES).unwrap().unwrap()
    }

    fn store_evidence(profile: &Library, evidence: &Document) {
        let mut database = db::open(profile.root()).unwrap();
        db::write_document(&mut database, WORKSPACES, None, evidence).unwrap();
    }

    #[test]
    fn a_profile_without_a_sessions_folder_still_snapshots() {
        let temporary = tempfile::tempdir().unwrap();
        let profile = Library::open(temporary.path().join("source")).unwrap();
        fs::remove_dir(profile.root().join("sessions")).unwrap();
        let copy = temporary.path().join("snapshot.db");
        let _cleanup = snapshot(profile.root(), &copy).unwrap();
        let mut exported = rusqlite::Connection::open(&copy).unwrap();
        let evidence = db::read_document(&mut exported, WORKSPACES).unwrap().unwrap();
        assert!(evidence.records.is_empty());
    }

    #[test]
    fn restore_ignores_records_that_are_not_sessions() {
        let temporary = tempfile::tempdir().unwrap();
        let profile = Library::open(temporary.path().join("source")).unwrap();
        let chat = profile.create_session(None, Some("Private workspace")).unwrap();
        let workspace = chat.directory.join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        let original = save_settings(&chat.directory, &workspace, &workspace);
        let mut evidence = exported_evidence(&profile, &temporary.path().join("snapshot.db"));
        assert_eq!(evidence.records.len(), 1);
        evidence.records[0].0 = "folder".into();
        store_evidence(&profile, &evidence);
        restore_workspaces(profile.root(), &temporary.path().join("restored")).unwrap();
        assert_eq!(fs::read(chat.directory.join("gateway.json")).unwrap(), original);
    }

    #[test]
    fn restore_reports_settings_it_cannot_read() {
        let temporary = tempfile::tempdir().unwrap();
        let profile = Library::open(temporary.path().join("source")).unwrap();
        let chat = profile.create_session(None, Some("Private workspace")).unwrap();
        let workspace = chat.directory.join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        save_settings(&chat.directory, &workspace, &workspace);
        let evidence = exported_evidence(&profile, &temporary.path().join("snapshot.db"));
        store_evidence(&profile, &evidence);
        fs::remove_file(chat.directory.join("gateway.json")).unwrap();
        fs::create_dir(chat.directory.join("gateway.json")).unwrap();
        assert!(restore_workspaces(profile.root(), &temporary.path().join("restored")).is_err());
    }

    #[test]
    fn failed_profile_snapshot_removes_its_temporary_database_copy() {
        let temporary = tempfile::tempdir().unwrap();
        let profile = Library::open(temporary.path().join("source")).unwrap();
        let sessions = profile.root().join("sessions");
        fs::remove_dir(&sessions).unwrap();
        fs::write(sessions, "not a directory").unwrap();
        let copy = profile.root().join("mercury-export.db");
        assert!(snapshot(profile.root(), &copy).is_err());
        assert!(!copy.exists());
    }

    #[test]
    fn an_old_profile_without_a_database_needs_no_workspace_evidence() {
        let temporary = tempfile::tempdir().unwrap();
        let profile = temporary.path().join("legacy");
        fs::create_dir(&profile).unwrap();
        let copy = profile.join("mercury-export.db");
        let _cleanup = snapshot(&profile, &copy).unwrap();
        assert!(!copy.exists());
        restore_workspaces(&profile, &temporary.path().join("restored")).unwrap();
        assert!(!profile.join(db::FILE).exists());
    }

    #[cfg(unix)]
    #[test]
    fn non_unicode_profile_paths_leave_unmatched_workspace_settings_usable() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

        let temporary = tempfile::tempdir().unwrap();
        let profile = Library::open(temporary.path().join("source")).unwrap();
        let chat = profile
            .create_session(None, Some("External workspace"))
            .unwrap();
        let external = temporary.path().join("external-project");
        fs::create_dir(&external).unwrap();
        let original = save_settings(&chat.directory, &external, &external);
        let copy = temporary.path().join("snapshot.db");
        db::snapshot(profile.root(), &copy).unwrap();
        record_workspaces(profile.root(), &copy).unwrap();
        let mut exported = rusqlite::Connection::open(&copy).unwrap();
        let evidence = db::read_document(&mut exported, WORKSPACES)
            .unwrap()
            .unwrap();
        assert_eq!(evidence.records.len(), 1);
        drop(exported);
        let mut database = db::open(profile.root()).unwrap();
        db::write_document(&mut database, WORKSPACES, None, &evidence).unwrap();
        drop(database);
        let non_unicode = temporary.path().join(OsStr::from_bytes(b"profile-\xff"));
        restore_workspaces(profile.root(), &non_unicode).unwrap();
        assert_eq!(
            fs::read(chat.directory.join("gateway.json")).unwrap(),
            original
        );

        assert!(
            private_workspace_binding(&non_unicode, &chat.id).is_none(),
            "unrepresentable paths cannot prove a JSON cwd"
        );
        // Unix paths can hold arbitrary bytes in memory, but APFS rejects these names on disk.
        // Keep the real source-directory round trip on Linux, where the fixture is supported.
        #[cfg(target_os = "linux")]
        {
            fs::create_dir_all(non_unicode.join("sessions").join(&chat.id)).unwrap();
            record_workspaces(&non_unicode, &copy).unwrap();
            let mut exported = rusqlite::Connection::open(copy).unwrap();
            let evidence = db::read_document(&mut exported, WORKSPACES)
                .unwrap()
                .unwrap();
            assert!(evidence.records.is_empty(), "stale evidence is replaced");
        }
    }

    #[test]
    fn desktop_handoffs_and_gateway_restarts_stay_on_their_device() {
        use std::process::Command;
        let source = tempfile::tempdir().unwrap();
        let receiver = tempfile::tempdir().unwrap();
        let library = Library::open(source.path()).unwrap();
        let profile = library.create_profile("work").unwrap().path;
        let files = [
            "mercury-handoffs/link.uri",
            "mercury-handoffs/pending.tmp",
            "mercury-handoff.lock",
            "desktop-running.json",
            "desktop-recovery.json",
            "gateway-restarts.sqlite3",
            "gateway-restarts.sqlite3-journal",
            "gateway-restarts.sqlite3-wal",
            "gateway-restarts.sqlite3-shm",
            ".mercury-prompt-recall",
            ".mercury-prompt-recall.lock",
        ];
        let nested = "profiles/bot/profiles/child";
        let user_folder = "project/profiles/example";
        for name in files {
            for root in [profile.clone(), profile.join(nested), profile.join(user_folder)] {
                let file = root.join(name);
                fs::create_dir_all(file.parent().unwrap()).unwrap();
                fs::write(file, name).unwrap();
            }
        }
        let archive = source.path().join("work.tar.gz");
        library.export_profile("work", &archive).unwrap();
        let output = Command::new("tar")
            .arg("-tzf")
            .arg(&archive)
            .output()
            .unwrap();
        assert!(output.status.success());
        let listing = String::from_utf8(output.stdout).unwrap();
        for file in files {
            assert!(
                !listing.lines().any(|line| line == format!("work/{file}")),
                "{file}"
            );
            assert!(
                !listing.lines().any(|line| line == format!("work/{nested}/{file}")),
                "{nested}/{file}"
            );
            assert!(
                listing
                    .lines()
                    .any(|line| line == format!("work/{user_folder}/{file}"))
            );
        }

        // Older archives may contain queued links and another owner's recall consent.
        let old = source.path().join("old.tar.gz");
        assert!(
            Command::new("tar")
                .arg("-czf")
                .arg(&old)
                .arg("-C")
                .arg(library.profiles_dir())
                .arg("work")
                .status()
                .unwrap()
                .success()
        );
        let other = Library::open(receiver.path()).unwrap();
        other.import_profile(&old).unwrap();
        let restored = other.profile_path("work").unwrap();
        for file in files {
            assert!(profile.join(file).is_file());
            assert!(profile.join(nested).join(file).is_file());
            assert!(!restored.join(file).exists());
            assert!(!restored.join(nested).join(file).exists());
            assert_eq!(
                fs::read_to_string(restored.join(user_folder).join(file)).unwrap(),
                file
            );
        }
    }
}
