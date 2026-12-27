use super::*;
use mercury_engine::memory::MemoryStore;
use serde_json::{Value, json};

#[test]
fn a_pre_deletion_backup_does_not_reactivate_notes_or_change_a_persona() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let source = Library::open(dir.path().join("home"))?;
    let home = source.root();
    fs::write(home.join("SOUL.md"), "Original instructions")?;
    let notes = home.join("memories");
    let mut store = MemoryStore::open(&notes)?;
    let write =
        store.prepare(&json!({"action":"add","target":"memory","content":"Purple seed"}))?;
    assert_eq!(store.apply_approved(write)?["success"], true);
    fs::write(notes.join("USER.md"), "User preference")?;
    fs::write(notes.join("MEMORY.md.bak.1"), "Older hidden facts")?;
    fs::write(notes.join("provider.db"), "Private index")?;
    fs::write(home.join("honcho.json"), "Provider credentials")?;
    fs::write(home.join("desktop-preferences.json"), "{}")?;
    let before = dir.path().join("before.json");
    source.export_native_backup(&before)?;
    let plan = inspect_native_backup(&before)?;
    assert_eq!(
        plan.memory_recovery_files(),
        ["SOUL.md", "memories/MEMORY.md", "memories/USER.md"]
    );

    let remove =
        store.prepare(&json!({"action":"remove","target":"memory","old_text":"Purple seed"}))?;
    assert_eq!(store.apply_approved(remove)?["success"], true);
    fs::write(home.join("SOUL.md"), "Current instructions")?;
    let after = dir.path().join("after.json");
    source.export_native_backup(&after)?;
    let fresh = inspect_native_backup(&after)?;
    let report = source.import_native_backup(&plan)?;
    let recovered = report.recovery_directory.join("profile");
    assert_eq!(
        fs::read_to_string(recovered.join("SOUL.md"))?,
        "Original instructions"
    );
    assert_eq!(
        fs::read_to_string(recovered.join("memories/MEMORY.md"))?,
        "Purple seed"
    );
    assert_eq!(
        fs::read_to_string(recovered.join("memories/USER.md"))?,
        "User preference"
    );
    for name in [
        "memories/provider.db",
        "memories/MEMORY.md.bak.1",
        "memories/MEMORY.md.lock",
        "honcho.json",
    ] {
        assert!(!recovered.join(name).exists());
    }
    let manifest: Value =
        serde_json::from_slice(&fs::read(report.recovery_directory.join("manifest.json"))?)?;
    assert_eq!(
        manifest["memory_recovery_files"],
        json!(plan.memory_recovery_files())
    );
    let scope = manifest["memory_scope"].as_str().unwrap();
    assert!(scope.contains("Reliquary") && scope.contains("plugin"));
    let library = Library::open(home)?;
    assert_eq!(
        fs::read_to_string(library.root().join("SOUL.md"))?,
        "Current instructions"
    );
    assert!(MemoryStore::open(&notes)?.entries("memory")?.is_empty());

    let other = Library::open(dir.path().join("other"))?;
    let restored = other
        .import_native_backup(&fresh)?
        .recovery_directory
        .join("profile");
    assert_eq!(fs::read(restored.join("memories/MEMORY.md"))?, b"");
    assert_eq!(
        fs::read_to_string(restored.join("SOUL.md"))?,
        "Current instructions"
    );
    assert!(!other.root().join("SOUL.md").exists());
    assert!(!other.root().join("memories/MEMORY.md").exists());
    Ok(())
}

#[test]
fn recovery_keeps_each_providers_records_and_selection_with_the_source() -> Result<()> {
    use mercury_engine::settings::ProfileSettings;

    for mode in [
        "auto",
        "notes",
        "off",
        "reliquary",
        "external",
        "plugin:fixture",
    ] {
        let dir = tempfile::tempdir()?;
        let source = Library::open(dir.path().join("source"))?;
        let target = Library::open(dir.path().join("target"))?;
        let settings = |library: &Library| ProfileSettings::load(library.root());
        for (library, selected) in [
            (&source, mode),
            (&target, if mode == "off" { "notes" } else { "off" }),
        ] {
            ProfileSettings::update(
                library.root(),
                json!({"memory_provider":selected}).as_object().unwrap(),
            )?;
        }
        let source_settings = settings(&source)?;
        let target_settings = settings(&target)?;
        let private = [
            "reliquary/capture-enrollment-v1.json",
            "plugin-data/fixture/records",
            "memories/provider.db",
        ];
        for path in private {
            let file = source.root().join(path);
            fs::create_dir_all(file.parent().unwrap())?;
            fs::write(file, "provider-owned")?;
        }
        fs::write(source.root().join("memories/USER.md"), "Use metric units.")?;
        fs::write(source.root().join("SOUL.md"), "Source persona")?;
        fs::create_dir_all(target.root().join("memories"))?;
        let active = target.root().join("memories/USER.md");
        fs::write(&active, "Existing preference")?;
        let archive = dir.path().join("transfer.json");
        source.export_native_backup(&archive)?;
        let plan = inspect_native_backup(&archive)?;
        assert_eq!(plan.memory_recovery_files(), ["SOUL.md", "memories/USER.md"], "{mode}");
        let request = target.review_native_backup(&archive)?;
        assert_eq!(request.memory_recovery_files(), plan.memory_recovery_files());
        let recovered = target.restore_native_backup(&request)?.recovery_directory;
        let copies = recovered.join("profile");
        assert_eq!(
            fs::read_to_string(copies.join("memories/USER.md"))?,
            "Use metric units."
        );
        assert_eq!(fs::read_to_string(&active)?, "Existing preference");
        for path in private {
            assert!(!copies.join(path).exists(), "{mode}: {path}");
            assert!(!target.root().join(path).exists(), "{mode}: {path}");
            assert_eq!(
                fs::read_to_string(source.root().join(path))?,
                "provider-owned"
            );
        }
        assert_eq!(settings(&source)?, source_settings);
        assert_eq!(settings(&target)?, target_settings);

        verify_retry_after_reopen(target, &archive, &recovered, mode)?;
        assert_eq!(settings(&source)?, source_settings);
    }
    Ok(())
}

fn verify_retry_after_reopen(
    target: Library,
    archive: &Path,
    recovered: &Path,
    mode: &str,
) -> Result<()> {
    use mercury_engine::settings::ProfileSettings;

    let active = target.root().join("memories/USER.md");
    let copies = recovered.join("profile");
    // An operator can change the destination after a successful restore
    // but before discovering that the first reply was lost.
    let target_root = target.root().to_owned();
    let provider = if mode == "off" { "off" } else { "notes" };
    ProfileSettings::update(
        target.root(),
        json!({"memory_provider":provider}).as_object().unwrap(),
    )?;
    fs::write(&active, "Changed after restore")?;
    fs::write(target.root().join("SOUL.md"), "New persona")?;
    drop(target);
    let reopened = Library::open(target_root)?;
    let retry = reopened.review_native_backup(archive)?;
    let replay = reopened.restore_native_backup(&retry)?;
    assert_eq!(replay.recovery_directory, recovered, "{mode}");
    assert_eq!(ProfileSettings::load(reopened.root())?.memory_provider.as_id(), provider);
    assert_eq!(fs::read_to_string(&active)?, "Changed after restore");
    assert_eq!(fs::read_to_string(reopened.root().join("SOUL.md"))?, "New persona");
    assert_eq!(fs::read_to_string(copies.join("memories/USER.md"))?, "Use metric units.");
    assert_eq!(fs::read_to_string(copies.join("SOUL.md"))?, "Source persona");
    Ok(())
}
