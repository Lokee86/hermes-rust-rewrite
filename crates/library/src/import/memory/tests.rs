use super::*;
use mercury_engine::settings::{MemoryProvider, ProfileSettings};

fn setup(config: &str) -> Result<(TempDir, PathBuf, Library)> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("upstream");
    fs::create_dir_all(root.join("memories"))?;
    fs::write(root.join("config.yaml"), config)?;
    fs::write(root.join(PERSONA), "Speak briefly.\r\n")?;
    fs::write(root.join(MEMORY), "Violet seed\n")?;
    fs::write(root.join(USER), "Uses tabs.\n")?;
    let library = Library::open(dir.path().join("target"))?;
    Ok((dir, root, library))
}

fn import(library: &Library, root: &Path) -> Result<ProfileImportReport> {
    library.import_upstream_profile(root, &preview_upstream_profile(root)?)
}

fn note_store(library: &Library) -> Result<MemoryStore> {
    MemoryStore::open(&library.root().join("memories"))
}

fn forget_seed(library: &Library) -> Result<()> {
    let mut notes = note_store(library)?;
    let remove =
        notes.prepare(&json!({"target":"memory","action":"remove","old_text":"Violet seed"}))?;
    assert_eq!(notes.apply_approved(remove)?["success"], true);
    Ok(())
}

#[test]
fn a_forgotten_fact_and_a_removed_persona_stay_gone_on_retry_after_restart() -> Result<()> {
    let (dir, root, library) = setup("memory: {provider: notes}")?;
    let preview = preview_upstream_profile(&root)?;
    assert_eq!(preview.profile_text_digests.len(), 4);
    assert!(
        preview
            .items
            .iter()
            .any(|item| item.kind == PreviewKind::Persona && item.reason.contains("persona"))
    );
    assert!(
        preview
            .items
            .iter()
            .any(|item| item.kind == PreviewKind::Memory && item.reason.contains("notes"))
    );
    let initial = library.import_upstream_profile(&root, &preview)?;
    assert_eq!(initial.copied.len(), 4);
    assert!(initial.pending.is_empty());
    assert_eq!(import(&library, &root)?.copied, initial.copied);
    assert_eq!(
        fs::read(library.root().join(PERSONA))?,
        b"Speak briefly.\r\n"
    );
    for _ in 0..2 {
        let context = note_store(&library)?.frozen_context().join(" ");
        assert!(context.contains("Violet seed") && context.contains("Uses tabs."));
    }
    let other = Library::open(dir.path().join("other"))?;
    assert!(note_store(&other)?.frozen_context().is_empty());

    forget_seed(&library)?;
    fs::remove_file(library.root().join(PERSONA))?;
    fs::write(library.root().join(USER), "  \n")?;
    let target = library.root().to_owned();
    drop(library);
    let library = Library::open(&target)?;
    let report = import(&library, &root)?;
    assert_eq!(report.pending.len(), 3);
    assert!(
        report
            .pending
            .iter()
            .all(|item| item.reason.contains("cleared"))
    );
    assert!(!target.join(PERSONA).exists());
    assert!(note_store(&library)?.frozen_context().is_empty());
    assert_eq!(fs::read(target.join(USER))?, b"  \n");
    assert_eq!(fs::read(root.join(MEMORY))?, b"Violet seed\n");
    assert_eq!(fs::read(root.join(PERSONA))?, b"Speak briefly.\r\n");
    assert_eq!(preview_upstream_profile(&root)?, preview);

    fs::remove_file(target.join(MEMORY))?;
    fs::write(root.join(MEMORY), "Another fact")?;
    assert_eq!(import(&library, &root)?.pending.len(), 3);
    assert!(!target.join(MEMORY).exists());
    assert!(import(&other, &root)?.pending.is_empty());
    assert_eq!(note_store(&other)?.entries("memory")?, ["Another fact"]);
    Ok(())
}

#[test]
fn a_first_import_respects_an_explicitly_cleared_note_and_tracks_identical_text() -> Result<()> {
    let (_dir, root, library) = setup("{}")?;
    fs::create_dir_all(library.root().join("memories"))?;
    fs::write(library.root().join(MEMORY), "")?;
    fs::copy(root.join(USER), library.root().join(USER))?;
    let report = import(&library, &root)?;
    assert_eq!(report.pending.len(), 1);
    assert_eq!(report.pending[0].label, MEMORY);
    fs::remove_file(library.root().join(USER))?;
    assert_eq!(import(&library, &root)?.pending.len(), 2);
    assert!(!library.root().join(USER).exists());
    assert_eq!(fs::read(library.root().join(MEMORY))?, b"");
    Ok(())
}

#[test]
fn a_changed_persona_note_or_configuration_requires_new_review() -> Result<()> {
    let (_dir, root, library) = setup("memory: {provider: mem0} # a")?;
    for name in [PERSONA, MEMORY, USER, "config.yaml"] {
        let reviewed = preview_upstream_profile(&root)?;
        let path = root.join(name);
        let initial = fs::read(&path)?;
        let mut changed = initial.clone();
        if name == "config.yaml" {
            changed = b"memory: {provider: mem0} # b".to_vec();
        } else {
            changed[0] = b'X';
        }
        assert_eq!(changed.len(), initial.len());
        fs::write(&path, changed)?;
        let error = library
            .import_upstream_profile(&root, &reviewed)
            .unwrap_err();
        assert!(error.to_string().contains("changed after"));
        assert!(reviewed_bytes(&root, name, &reviewed).is_err());
        fs::write(path, initial)?;
    }
    assert!(!library.root().join(PERSONA).exists());
    assert!(!library.root().join(MEMORY).exists());
    Ok(())
}

#[test]
fn only_portable_text_moves_and_private_provider_names_never_appear_in_reports() -> Result<()> {
    let (_dir, root, library) = setup("memory: {provider: 'https://private.invalid/secret'}")?;
    for name in [
        "private-index.db",
        "MEMORY.md.bak.1",
        "USER.md.lock",
        "private-key.json",
    ] {
        fs::write(root.join("memories").join(name), "secret placeholder")?;
    }
    fs::create_dir(root.join("memories/provider"))?;
    let preview = preview_upstream_profile(&root)?;
    let report = library.import_upstream_profile(&root, &preview)?;
    for output in [
        serde_json::to_string(&preview)?,
        serde_json::to_string(&report.pending)?,
    ] {
        assert!(!output.contains("private-"));
        assert!(!output.contains("secret"));
        assert!(output.contains("External or plugin"));
        assert!(output.contains("Provider databases"));
    }
    assert_eq!(report.pending.len(), 2);
    assert!(
        report
            .pending
            .iter()
            .all(|item| item.disposition == Disposition::Skip)
    );
    assert_eq!(
        ProfileSettings::load(library.root())?.memory_provider,
        MemoryProvider::Auto
    );
    assert!(!library.root().join("memories/MEMORY.md.bak.1").exists());
    assert!(!library.root().join("memories/private-key.json").exists());
    assert!(root.join("memories/private-key.json").exists());
    assert_eq!(note_store(&library)?.entries("user")?, ["Uses tabs."]);
    Ok(())
}

#[test]
fn external_stores_require_separate_consent_and_keep_the_destinations_choice() -> Result<()> {
    let (_dir, root, library) = setup("memory: {provider: honcho}")?;
    ProfileSettings::update(
        library.root(),
        json!({"memory_provider":"notes"}).as_object().unwrap(),
    )?;
    for (source, message) in [
        ("honcho", "honcho"),
        ("mem0", "mem0"),
        ("reliquary", "shared stores"),
        ("plugin:custom", "Memory plugin"),
        ("external", "External memory"),
        // Settings only recognize an exact opt-out. Preserve the review notice for other spellings.
        (" off ", "External or plugin"),
    ] {
        fs::write(
            root.join("config.yaml"),
            format!("memory:\n  provider: '{source}'\n"),
        )?;
        let preview = preview_upstream_profile(&root)?;
        let report = library.import_upstream_profile(&root, &preview)?;
        assert_eq!(report.pending.len(), 1);
        assert!(report.pending[0].reason.contains(message));
        assert!(preview.items.contains(&report.pending[0]));
        assert_eq!(
            ProfileSettings::load(library.root())?.memory_provider,
            MemoryProvider::Notes
        );
    }
    Ok(())
}

#[test]
fn opting_out_keeps_provider_boundaries_in_preview_and_report() -> Result<()> {
    for (source, boundary) in [
        ("reliquary", "project grants"),
        ("external", "External memory"),
        ("plugin:personal", "Memory plugin"),
        ("mem0", "mem0"),
        ("private-store", "External or plugin"),
        (" off ", "External or plugin"),
    ] {
        let config =
            format!("agent: {{disabled_toolsets: [memory]}}\nmemory: {{provider: '{source}'}}");
        let (_dir, root, library) = setup(&config)?;
        let preview = preview_upstream_profile(&root)?;
        let report = library.import_upstream_profile(&root, &preview)?;
        for items in [&preview.items, &report.pending] {
            let mut notices = items
                .iter()
                .filter(|item| item.origin == "upstream:memory:provider");
            let item = notices.next().expect("missing provider notice");
            assert!(notices.next().is_none());
            assert_eq!(item.disposition, Disposition::Skip);
            assert!(item.reason.contains("switched off"));
            assert!(item.reason.contains(boundary), "{source}: {}", item.reason);
            assert!(!item.reason.contains("personal") && !item.reason.contains("private-store"));
            assert!(!item.reason.contains("' off '"));
        }
        assert_eq!(
            ProfileSettings::load(library.root())?.memory_provider,
            MemoryProvider::Off
        );
        assert!(!library.root().join(MEMORY).exists() && !library.root().join(USER).exists());
        assert_eq!(preview_upstream_profile(&root)?, preview);
    }
    Ok(())
}

#[test]
fn a_forgotten_note_stays_inactive_across_providers_and_transfers() -> Result<()> {
    for mode in [
        "auto",
        "notes",
        "off",
        "reliquary",
        "external",
        "plugin:fixture",
    ] {
        let (dir, root, library) = setup("memory: {provider: notes}")?;
        assert!(import(&library, &root)?.pending.is_empty());
        let archive = dir.path().join("before.json");
        library.export_native_backup(&archive)?;
        forget_seed(&library)?;
        ProfileSettings::update(
            library.root(),
            json!({"memory_provider":mode}).as_object().unwrap(),
        )?;
        drop(library);

        let library = Library::open(dir.path().join("target"))?;
        let reviewed = library.review_native_backup(&archive)?;
        let restored = library.restore_native_backup(&reviewed)?.recovery_directory;
        assert_eq!(
            fs::read(restored.join("profile").join(MEMORY))?,
            b"Violet seed\n"
        );
        assert!(
            note_store(&library)?.entries("memory")?.is_empty(),
            "{mode}"
        );
        assert_eq!(
            ProfileSettings::load(library.root())?
                .memory_provider
                .as_id(),
            mode
        );

        // Retry a forward import from a source now using the same provider.
        fs::write(
            root.join("config.yaml"),
            format!("memory: {{provider: '{mode}'}}"),
        )?;
        fs::write(root.join("memories/provider.db"), "source record")?;
        let preview = preview_upstream_profile(&root)?;
        let report = library.import_upstream_profile(&root, &preview)?;
        let reason = if mode == "off" { "disabled" } else { "cleared" };
        assert!(
            report
                .pending
                .iter()
                .any(|i| i.label == MEMORY && i.reason.contains(reason)),
            "{mode}"
        );
        assert!(
            report
                .pending
                .iter()
                .any(|i| i.origin == "upstream:memory:other")
        );
        assert!(!library.root().join("memories/provider.db").exists());
        assert_eq!(
            fs::read(root.join("memories/provider.db"))?,
            b"source record"
        );
        assert_eq!(preview_upstream_profile(&root)?, preview);
        assert_eq!(
            ProfileSettings::load(library.root())?
                .memory_provider
                .as_id(),
            mode
        );
        assert!(
            note_store(&library)?.entries("memory")?.is_empty(),
            "{mode}"
        );
        assert_eq!(note_store(&library)?.entries("user")?, ["Uses tabs."]);
    }
    Ok(())
}

#[test]
fn independently_disabled_notes_and_a_full_opt_out_survive_import() -> Result<()> {
    for (flag, enabled, disabled) in [
        ("memory_enabled", USER, MEMORY),
        ("user_profile_enabled", MEMORY, USER),
    ] {
        let (_dir, root, library) = setup(&format!("memory: {{{flag}: false}}"))?;
        let report = import(&library, &root)?;
        assert_eq!(report.pending.len(), 1);
        assert_eq!(report.pending[0].label, disabled);
        assert!(report.pending[0].reason.contains("disabled"));
        assert!(!library.root().join(disabled).exists());
        assert!(library.root().join(enabled).exists());
        let settings = serde_json::to_value(ProfileSettings::load(library.root())?)?;
        assert_eq!(settings[flag], false);
        assert_eq!(settings["memory_provider"], "auto");
    }
    for (config, named_provider) in [
        (
            "agent: {disabled_toolsets: [web, memory]}\nmemory: {provider: honcho}",
            true,
        ),
        ("memory: {provider: off}", false),
    ] {
        let (_dir, root, library) = setup(config)?;
        let report = import(&library, &root)?;
        assert_eq!(report.pending.len(), 3);
        let mut providers = report
            .pending
            .iter()
            .filter(|item| item.origin == "upstream:memory:provider");
        let reason = &providers.next().unwrap().reason;
        assert!(providers.next().is_none());
        assert!(reason.contains("switched off"));
        assert_eq!(reason.contains("honcho"), named_provider);
        assert!(!reason.contains("External or plugin"));
        assert!(!reason.contains("Only enabled Markdown notes"));
        let reopened = Library::open(library.root())?;
        assert_eq!(
            ProfileSettings::load(reopened.root())?.memory_provider,
            MemoryProvider::Off
        );
        assert!(reopened.root().join(PERSONA).is_file());
        assert!(!reopened.root().join(MEMORY).exists());
        assert!(!reopened.root().join(USER).exists());
    }
    let (_dir, root, library) = setup(
        "agent: {disabled_toolsets: [web]}\nmemory: {memory_enabled: true, user_profile_enabled: true}",
    )?;
    assert!(import(&library, &root)?.pending.is_empty());
    assert_eq!(
        ProfileSettings::load(library.root())?.memory_provider,
        MemoryProvider::Auto
    );
    Ok(())
}

#[test]
fn malformed_or_oversized_text_and_unreadable_settings_stay_pending() -> Result<()> {
    let (_dir, root, library) = setup("memory: [")?;
    let report = import(&library, &root)?;
    assert_eq!(
        report
            .pending
            .iter()
            .filter(|item| item.reason.contains("invalid configuration"))
            .count(),
        2
    );
    assert!(!library.root().join(MEMORY).exists());
    fs::write(root.join("config.yaml"), "{}")?;
    fs::write(root.join(PERSONA), [0xff])?;
    fs::write(root.join(MEMORY), b"contains\0null")?;
    fs::write(root.join(USER), vec![b'a'; 8 * 1024 * 1024 + 1])?;
    let report = import(&library, &root)?;
    assert_eq!(report.pending.len(), 3);
    assert!(
        report
            .pending
            .iter()
            .all(|item| item.disposition == Disposition::Skip && item.reason.contains("UTF-8"))
    );
    assert_eq!(
        fs::read(library.root().join(PERSONA))?,
        b"Speak briefly.\r\n"
    );
    assert!(!library.root().join(MEMORY).exists());
    assert!(!library.root().join(USER).exists());
    fs::write(root.join(USER), vec![b'x'; 8 * 1024 * 1024])?;
    assert_eq!(read_text(&root, USER)?.len(), 8 * 1024 * 1024);
    Ok(())
}

#[cfg(unix)]
#[test]
fn linked_files_and_linked_directories_cannot_supply_or_receive_notes() -> Result<()> {
    use std::os::unix::fs::symlink;
    let (dir, root, library) = setup("{}")?;
    let other = dir.path().join("outside");
    fs::create_dir(&other)?;
    fs::write(other.join("file"), "Outside text")?;
    fs::remove_file(root.join(PERSONA))?;
    symlink(other.join("file"), root.join(PERSONA))?;
    fs::remove_file(root.join(USER))?;
    fs::hard_link(other.join("file"), root.join(USER))?;
    fs::remove_file(root.join(MEMORY))?;
    symlink("USER.md", root.join(MEMORY))?;
    assert_eq!(import(&library, &root)?.pending.len(), 3);
    assert!(!library.root().join(PERSONA).exists());
    assert!(!library.root().join(USER).exists());

    fs::rename(root.join("memories"), root.join("old"))?;
    symlink(&other, root.join("memories"))?;
    let report = import(&library, &root)?;
    assert!(
        report
            .pending
            .iter()
            .any(|item| item.origin == "upstream:memory:other")
    );
    fs::remove_file(root.join("memories"))?;
    fs::create_dir(root.join("memories"))?;
    fs::write(root.join(MEMORY), "New")?;
    symlink(&other, library.root().join("memories"))?;
    assert!(import(&library, &root).is_err());
    assert!(!other.join("MEMORY.md").exists());
    assert_eq!(fs::read(other.join("file"))?, b"Outside text");

    fs::remove_file(root.join("config.yaml"))?;
    symlink(other.join("file"), root.join("config.yaml"))?;
    let error = preview_upstream_profile(&root).unwrap_err();
    assert!(format!("{error:#}").contains("config.yaml"));
    Ok(())
}

#[test]
fn a_failed_file_inspection_is_distinct_from_an_absent_file() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let ordinary = dir.path().join("ordinary");
    assert!(config_bytes(dir.path())?.is_none());
    assert_eq!(profile_files(dir.path())?, (vec![], false));
    fs::write(&ordinary, "data")?;
    let invalid = Path::new("invalid\0path");
    assert!(metadata(invalid).is_err());
    assert!(profile_files(invalid).is_err());
    assert!(config_bytes(invalid).is_err());
    assert!(check_root(&ordinary).is_err());
    assert!(profile_files(&ordinary).is_err());
    assert!(config_bytes(&ordinary).is_err());
    assert!(config_bytes(dir.path())?.is_none());
    Ok(())
}
