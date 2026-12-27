use super::*;
use crate::import::preview::tests::profile;

const SKILL: &str = "---\nname: deploy-check\ndescription: Check a deploy before it ships\n---\nRun the checks in references/steps.md.\n";

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn import(library: &Library, root: &Path) -> ProfileImportReport {
    let preview = preview_upstream_profile(root).unwrap();
    library.import_upstream_profile(root, &preview).unwrap()
}

/// The persona and note files among `items`; settings have their own tests.
fn labels(items: &[PreviewItem]) -> Vec<&str> {
    let mut labels: Vec<&str> = items
        .iter()
        .filter(|item| matches!(item.kind, PreviewKind::Persona | PreviewKind::Memory))
        .map(|item| item.label.as_str())
        .collect();
    labels.sort_unstable();
    labels
}

#[test]
fn persona_notes_and_skills_arrive_and_skills_wait_for_review() {
    let fixture = profile();
    write(
        &fixture.root.join("skills/ops/deploy-check/SKILL.md"),
        SKILL,
    );
    write(
        &fixture
            .root
            .join("skills/ops/deploy-check/references/steps.md"),
        "1. Build\n2. Smoke test\n",
    );
    let references = fixture.root.join("skills/ops/deploy-check/references");
    write(&references.join("a/b/c/deep.md"), "Four folders down.\n");
    let directory = tempfile::tempdir().unwrap();
    let library = Library::open(directory.path().join("mercury")).unwrap();

    let first = import(&library, &fixture.root);
    assert_eq!(labels(&first.copied), ["SOUL.md", "memories/MEMORY.md"]);
    assert_eq!(
        fs::read_to_string(library.root().join("SOUL.md")).unwrap(),
        "Be brief.\n"
    );
    assert_eq!(
        fs::read_to_string(library.root().join("memories/MEMORY.md")).unwrap(),
        "Uses tabs.\n"
    );

    let [(item, review)] = first.reviews.as_slice() else {
        panic!("one skill review: {:?}", first.reviews)
    };
    assert_eq!(item.label, "ops/deploy-check");
    assert_eq!(review.skills, ["deploy-check"]);
    let store = Store::new(library.root());
    assert!(
        store.list(true).unwrap().is_empty(),
        "a staged skill is not used before its review is accepted"
    );
    let change = store.review(&review.id).unwrap();
    assert_eq!(change.skills, ["deploy-check"]);

    // A skill Mercury cannot hold as it is stays behind, with the reason.
    let invalid = first
        .pending
        .iter()
        .find(|item| item.label == "writing/release-notes")
        .unwrap();
    assert!(
        invalid.reason.starts_with("Not staged: SKILL.md"),
        "{}",
        invalid.reason
    );

    // Importing again copies nothing twice and reuses the first review.
    let second = import(&library, &fixture.root);
    assert_eq!(labels(&second.copied), labels(&first.copied));
    assert_eq!(second.reviews[0].1.id, review.id);
    assert_eq!(store.reviews().unwrap().len(), 1);

    // Once accepted, the same skill is already there and nothing new is proposed.
    store.resolve(&review.id, &review.revision, true).unwrap();
    let files: Vec<String> = store
        .read_snapshot("deploy-check")
        .unwrap()
        .files
        .into_keys()
        .collect();
    assert_eq!(
        files,
        [
            "SKILL.md",
            "references/a/b/c/deep.md",
            "references/steps.md"
        ]
    );
    let third = import(&library, &fixture.root);
    assert!(third.reviews.is_empty(), "{:?}", third.reviews);
    assert!(
        third
            .copied
            .iter()
            .any(|item| item.label == "ops/deploy-check")
    );
}

#[test]
fn imported_ownership_survives_cross_client_edit_and_reviewed_rollback() {
    let fixture = profile();
    let path = fixture.root.join("skills/ops/deploy-check/SKILL.md");
    write(&path, SKILL);
    let directory = tempfile::tempdir().unwrap();
    let library = Library::open(directory.path().join("destination")).unwrap();
    let reviewer = Store::new(library.root());
    let report = import(&library, &fixture.root);
    let proposed = &report.reviews[0].1;
    assert!(reviewer.list(false).unwrap().is_empty());
    let detail = reviewer.review(&proposed.id).unwrap();
    assert_eq!(detail.origin, Some(ProposalOrigin::ProfileImport));
    assert_eq!(detail.revision, proposed.revision);
    reviewer.resolve(&detail.id, &detail.revision, true).unwrap();
    let read = || Store::new(library.root()).read_snapshot("deploy-check").unwrap();
    let first = read();
    assert_eq!(first.skill.origin, "profile_import");

    let edited = SKILL.replace("Run the checks", "Run all checks");
    let edit = reviewer.propose_from(
        vec![Operation {
            name: first.skill.name.clone(),
            action: SkillAction::Edit,
            expected_revision: Some(first.skill.revision),
            files: vec![FileEdit::Put { path: "SKILL.md".into(), content: edited.clone() }],
        }],
        ProposalSource { origin: ProposalOrigin::Refined, session_id: None },
    ).unwrap();
    let other = Store::new(library.root());
    let diff = other.review(&edit.id).unwrap();
    assert_eq!(diff.origin, Some(ProposalOrigin::Refined));
    assert!(serde_json::to_string(&diff.changes).unwrap().contains("Run all checks"));
    assert!(other.resolve(&edit.id, "stale", true).is_err());
    assert_eq!(read().files, first.files);
    other.resolve(&diff.id, &diff.revision, true).unwrap();
    assert_eq!(read().files["SKILL.md"], edited);
    let conflict = import(&library, &fixture.root);
    assert!(conflict.reviews.is_empty());
    let kept = conflict.pending.iter().find(|item| item.label == "ops/deploy-check").unwrap();
    assert_eq!(kept.origin, "upstream:skill:skills/ops/deploy-check");
    assert!(kept.reason.contains("already has") && kept.reason.contains("origin profile_import"));
    assert!(kept.reason.contains(&format!("revision {}", read().skill.revision)));
    assert_eq!(read().files["SKILL.md"], edited);

    let rollback = other.propose_rollback("deploy-check", first.skill.revision).unwrap();
    reviewer.resolve(&rollback.id, &rollback.revision, true).unwrap();
    let restored = read();
    assert_eq!(restored.files, first.files);
    assert_eq!(restored.skill.origin, "profile_import");
    assert!(restored.skill.revision > first.skill.revision);
    let matched = import(&library, &fixture.root);
    assert!(matched.reviews.is_empty());
    let same = matched.copied.iter().find(|item| item.label == "ops/deploy-check").unwrap();
    assert!(same.reason.contains("files match") && same.reason.contains("origin profile_import"));
    assert!(same.reason.contains(&format!("revision {}", restored.skill.revision)));
    assert_eq!(fs::read_to_string(path).unwrap(), SKILL);

    let archive = other.propose(vec![Operation {
        name: "deploy-check".into(),
        action: SkillAction::Archive,
        expected_revision: Some(restored.skill.revision),
        files: vec![],
    }]).unwrap();
    reviewer.resolve(&archive.id, &archive.revision, true).unwrap();
    let retry = import(&library, &fixture.root);
    assert!(retry.reviews.is_empty());
    assert!(retry.pending.iter().any(|item| item.label == "ops/deploy-check" && item.reason.contains("approved")));
    assert!(other.list(false).unwrap().is_empty());
}

#[test]
fn a_matching_source_does_not_claim_an_operator_skill_or_stage_a_conflicting_revision() {
    let fixture = profile();
    let source = fixture.root.join("skills/ops/deploy-check/SKILL.md");
    write(&source, SKILL);
    let directory = tempfile::tempdir().unwrap();
    let library = Library::open(directory.path().join("destination")).unwrap();
    let store = Store::new(library.root());
    let review = store.propose(vec![Operation {
        name: "deploy-check".into(),
        action: SkillAction::Create,
        expected_revision: None,
        files: vec![FileEdit::Put { path: "SKILL.md".into(), content: SKILL.into() }],
    }]).unwrap();
    store.resolve(&review.id, &review.revision, true).unwrap();
    let original = store.read_snapshot("deploy-check").unwrap();
    for matches in [true, false] {
        if !matches {
            write(&source, &SKILL.replace("Run the checks", "Run extra checks"));
        }
        let report = import(&library, &fixture.root);
        assert!(report.reviews.is_empty());
        let items = if matches { &report.copied } else { &report.pending };
        let row = items.iter().find(|item| item.label == "ops/deploy-check").unwrap();
        assert_eq!(row.origin, "upstream:skill:skills/ops/deploy-check");
        assert!(row.reason.contains("origin operator"), "{}", row.reason);
        assert!(row.reason.contains(if matches { "without a new review" } else { "name in SKILL.md" }));
        let saved = Store::new(library.root()).read_snapshot("deploy-check").unwrap();
        assert_eq!(saved.skill.origin, "operator");
        assert_eq!(saved.skill.revision, original.skill.revision);
        assert_eq!(saved.files, original.files);
    }

    let copy = fixture.root.join("skills/ops/deploy-extra/SKILL.md");
    let renamed = fs::read_to_string(&source).unwrap().replace("deploy-check", "deploy-extra");
    write(&copy, &renamed);
    let report = import(&library, &fixture.root);
    assert_eq!(report.reviews.len(), 1);
    let (_, review) = &report.reviews[0];
    assert_eq!(review.skills, ["deploy-extra"]);
    assert!(store.read_snapshot("deploy-extra").is_err());
    store.resolve(&review.id, &review.revision, true).unwrap();
    assert_eq!(store.read_snapshot("deploy-extra").unwrap().files["SKILL.md"], renamed);
    let kept = store.read_snapshot("deploy-check").unwrap();
    assert_eq!(kept.skill.revision, original.skill.revision);
    assert_eq!(kept.files, original.files);
}

#[test]
fn a_rejected_import_is_not_listed_as_awaiting_review_on_retry() {
    let fixture = profile();
    write(&fixture.root.join("skills/ops/deploy-check/SKILL.md"), SKILL);
    let directory = tempfile::tempdir().unwrap();
    let library = Library::open(directory.path().join("destination")).unwrap();
    let first = import(&library, &fixture.root);
    let (_, proposal) = &first.reviews[0];
    let store = Store::new(library.root());
    store.resolve(&proposal.id, &proposal.revision, false).unwrap();
    let retry = import(&library, &fixture.root);
    assert!(retry.reviews.is_empty());
    assert!(retry.pending.iter().any(|item| item.label == "ops/deploy-check" && item.reason.contains("rejected")));
    assert!(store.list(true).unwrap().is_empty());
    assert!(store.reviews().unwrap().is_empty());
}

#[test]
fn mercury_keeps_its_own_persona_and_notes() {
    let fixture = profile();
    let directory = tempfile::tempdir().unwrap();
    let library = Library::open(directory.path().join("mercury")).unwrap();
    write(&library.root().join("SOUL.md"), "Be thorough.\n");
    write(&library.root().join("memories/MEMORY.md"), "  \n");

    let report = import(&library, &fixture.root);
    let persona = report
        .pending
        .iter()
        .find(|item| item.kind == PreviewKind::Persona)
        .unwrap();
    assert!(
        persona.reason.contains("already has its own SOUL.md"),
        "{}",
        persona.reason
    );
    assert_eq!(
        fs::read_to_string(library.root().join("SOUL.md")).unwrap(),
        "Be thorough.\n"
    );
    assert_eq!(
        labels(&report.copied),
        ["memories/MEMORY.md"],
        "an empty note is filled in"
    );
    assert_eq!(
        fs::read_to_string(library.root().join("memories/MEMORY.md")).unwrap(),
        "Uses tabs.\n"
    );
}

#[test]
fn preview_explains_why_disabled_skills_stay_behind() {
    let fixture = profile();
    for (folder, name) in [
        ("ops/deploy-check", "deploy-check"),
        ("ops/old-deploy", "legacy-deploy"),
        ("notes/by-path", "by-path"),
        ("meta/hermes-agent", "hermes-agent"),
    ] {
        write(
            &fixture.root.join(format!("skills/{folder}/SKILL.md")),
            &SKILL.replace("deploy-check", name),
        );
    }
    // Disable by name and path, including the built-in skill that always stays enabled.
    write(
        &fixture.root.join("config.yaml"),
        "skills:\n  disabled: [legacy-deploy, notes/by-path, hermes-agent, old-deploy]\n",
    );
    let preview = preview_upstream_profile(&fixture.root).unwrap();
    let skill = |label: &str| {
        preview
            .items
            .iter()
            .find(|item| item.kind == PreviewKind::Skill && item.label == label)
            .unwrap()
    };
    for label in ["ops/old-deploy", "notes/by-path"] {
        let item = skill(label);
        assert_eq!(item.disposition, Disposition::Skip, "{label}");
        assert_eq!(item.destination, None, "{label}");
        assert!(
            item.reason.contains("turned off in the source profile"),
            "{}",
            item.reason
        );
    }
    for label in ["ops/deploy-check", "meta/hermes-agent"] {
        assert_eq!(skill(label).disposition, Disposition::Preserve, "{label}");
    }

    let directory = tempfile::tempdir().unwrap();
    let library = Library::open(directory.path().join("mercury")).unwrap();
    let report = library
        .import_upstream_profile(&fixture.root, &preview)
        .unwrap();
    let mut staged: Vec<&str> = report
        .reviews
        .iter()
        .map(|(item, _)| item.label.as_str())
        .collect();
    staged.sort_unstable();
    assert_eq!(staged, ["meta/hermes-agent", "ops/deploy-check"]);
    assert!(
        report
            .pending
            .iter()
            .chain(&report.copied)
            .all(|item| !item.label.ends_with("old-deploy") && !item.label.ends_with("by-path"))
    );
}

#[test]
fn disabled_skills_accept_one_name_or_a_stringified_list() {
    for disabled in ["legacy-deploy", "'[\"legacy-deploy\"]'"] {
        let fixture = profile();
        write(
            &fixture.root.join("skills/ops/old-deploy/SKILL.md"),
            &SKILL.replace("deploy-check", "legacy-deploy"),
        );
        write(
            &fixture.root.join("config.yaml"),
            &format!("skills:\n  disabled: {disabled}\n"),
        );
        let preview = preview_upstream_profile(&fixture.root).unwrap();
        let item = preview
            .items
            .iter()
            .find(|item| item.label == "ops/old-deploy")
            .unwrap();
        assert_eq!(item.disposition, Disposition::Skip, "{disabled}");
    }
}

#[test]
fn a_deep_reference_cannot_be_omitted_from_review_or_an_existing_skill_comparison() {
    let fixture = profile();
    let guide = fixture.root.join("skills/ops/deploy-check");
    write(&guide.join("SKILL.md"), SKILL);
    let directory = tempfile::tempdir().unwrap();
    let library = Library::open(directory.path().join("mercury")).unwrap();
    let store = Store::new(library.root());

    let check_pending = || {
        let report = import(&library, &fixture.root);
        assert!(report.reviews.is_empty());
        assert!(!report.copied.iter().any(|item| item.label == "ops/deploy-check"));
        assert!(report.pending.iter().any(|item| {
            item.label == "ops/deploy-check" && item.reason.contains("four folder levels")
        }));
    };
    let deep = guide.join("references/a/b/c/d/notes.md");
    write(&deep, "Keep this reference.");
    check_pending();
    assert!(store.reviews().unwrap().is_empty());

    let shallow = guide.join("references/a/b/c/notes.md");
    fs::rename(&deep, &shallow).unwrap();
    fs::remove_dir(deep.parent().unwrap()).unwrap();
    let report = import(&library, &fixture.root);
    let review = &report.reviews[0].1;
    store.resolve(&review.id, &review.revision, true).unwrap();
    write(&deep, "Additional local material.");
    check_pending();
    assert_eq!(store.read_snapshot("deploy-check").unwrap().files.len(), 2);
    assert_eq!(fs::read_to_string(deep).unwrap(), "Additional local material.");
}

#[test]
fn a_skill_over_sixty_four_files_stays_behind() {
    let fixture = profile();
    write(
        &fixture.root.join("skills/ops/big/SKILL.md"),
        &SKILL.replace("deploy-check", "big"),
    );
    for n in 0..64 {
        write(
            &fixture
                .root
                .join(format!("skills/ops/big/references/{n}.md")),
            "step\n",
        );
    }
    let directory = tempfile::tempdir().unwrap();
    let library = Library::open(directory.path().join("mercury")).unwrap();
    let report = import(&library, &fixture.root);
    let big = report
        .pending
        .iter()
        .find(|item| item.label == "ops/big")
        .unwrap();
    assert!(big.reason.contains("more than 64 files"), "{}", big.reason);
    assert!(report.reviews.is_empty());
}

#[cfg(unix)]
#[test]
fn an_unreadable_mercury_file_stops_the_import_and_stays_as_it_was() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = profile();
    let directory = tempfile::tempdir().unwrap();
    let library = Library::open(directory.path().join("mercury")).unwrap();
    let soul = library.root().join("SOUL.md");
    write(&soul, "Mine.\n");
    fs::set_permissions(&soul, fs::Permissions::from_mode(0o000)).unwrap();
    let preview = preview_upstream_profile(&fixture.root).unwrap();
    let result = library.import_upstream_profile(&fixture.root, &preview);
    fs::set_permissions(&soul, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(format!("{:#}", result.unwrap_err()).contains("SOUL.md"));
    assert_eq!(fs::read_to_string(&soul).unwrap(), "Mine.\n");
}

#[test]
fn conflicting_enabled_folders_never_compete_for_one_managed_identity() {
    let fixture = profile();
    let skills = fixture.root.join("skills");
    let make = |path: &str, text: &str| write(&skills.join(path).join("SKILL.md"), text);
    make("ops/deploy-check", SKILL);
    let other = SKILL.replace("Run the checks", "Verify the release");
    make("dev/deploy-check", &other);
    make("qa/deploy-check", SKILL);
    make(
        "docs/write-notes",
        &SKILL.replace("deploy-check", "write-notes"),
    );
    let preview = preview_upstream_profile(&fixture.root).unwrap();
    let conflicts = preview
        .items
        .iter()
        .filter(|item| item.label.ends_with("/deploy-check"))
        .collect::<Vec<_>>();
    assert_eq!(conflicts.len(), 3);
    for item in conflicts {
        assert_eq!(item.disposition, Disposition::Skip);
        assert!(item.destination.is_none());
        assert!(item.reason.contains("managed skill deploy-check"));
        assert!(item.reason.contains("disable"));
    }
    let directory = tempfile::tempdir().unwrap();
    let library = Library::open(directory.path().join("mercury")).unwrap();
    let report = library
        .import_upstream_profile(&fixture.root, &preview)
        .unwrap();
    assert_eq!(report.reviews.len(), 1);
    assert_eq!(report.reviews[0].0.label, "docs/write-notes");
    let store = Store::new(library.root());
    assert_eq!(store.reviews().unwrap().len(), 1);
    assert!(store.list(false).unwrap().is_empty());

    write(
        &fixture.root.join("config.yaml"),
        "skills:\n  disabled: [qa/deploy-check]\n",
    );
    let pair = preview_upstream_profile(&fixture.root).unwrap();
    for label in ["ops/deploy-check", "dev/deploy-check"] {
        let item = pair.items.iter().find(|item| item.label == label).unwrap();
        assert_eq!(item.disposition, Disposition::Skip);
        assert!(item.reason.contains("managed skill deploy-check"));
    }
    assert_eq!(import(&library, &fixture.root).reviews.len(), 1);

    // Once a single enabled copy remains, only that folder can reach review.
    write(
        &fixture.root.join("config.yaml"),
        "skills:\n  disabled: [ops/deploy-check, qa/deploy-check]\n",
    );
    assert!(
        library
            .import_upstream_profile(&fixture.root, &preview)
            .is_err()
    );
    let retry = import(&library, &fixture.root);
    let reviews = retry
        .reviews
        .iter()
        .filter(|(item, _)| item.label.ends_with("/deploy-check"))
        .collect::<Vec<_>>();
    assert_eq!(reviews.len(), 1);
    let (item, staged) = reviews[0];
    assert_eq!(item.label, "dev/deploy-check");
    assert_eq!(item.origin, "upstream:skill:skills/dev/deploy-check");
    assert!(store.list(false).unwrap().is_empty());
    let reviewer = Store::new(library.root());
    let detail = reviewer.review(&staged.id).unwrap();
    assert_eq!(detail.origin, Some(ProposalOrigin::ProfileImport));
    reviewer
        .resolve(&detail.id, &detail.revision, true)
        .unwrap();
    assert!(store.resolve(&detail.id, &detail.revision, false).is_err());
    let saved = Store::new(library.root())
        .read_snapshot("deploy-check")
        .unwrap();
    assert_eq!(saved.skill.origin, "profile_import");
    assert_eq!(saved.files["SKILL.md"], other);
    assert_eq!(
        fs::read_to_string(skills.join("ops/deploy-check/SKILL.md")).unwrap(),
        SKILL
    );
}

#[cfg(unix)]
#[test]
fn a_linked_reference_stops_only_its_guide_before_review() {
    use std::os::unix::fs::symlink;
    let fixture = profile();
    let guide = fixture.root.join("skills/ops/deploy-check");
    write(&guide.join("SKILL.md"), SKILL);
    let reference = guide.join("references/steps.md");
    let original = fixture.root.join("reference-source.md");
    write(&original, "This reference stays at its source.\n");
    fs::create_dir_all(reference.parent().unwrap()).unwrap();
    symlink(&original, &reference).unwrap();
    write(
        &fixture.root.join("skills/ok/SKILL.md"),
        &SKILL.replace("deploy-check", "ok"),
    );
    let directory = tempfile::tempdir().unwrap();
    let library = Library::open(directory.path().join("mercury")).unwrap();
    let report = import(&library, &fixture.root);
    assert_eq!(report.reviews.len(), 1);
    assert_eq!(report.reviews[0].0.label, "ok");
    let failed = report
        .pending
        .iter()
        .find(|item| item.label == "ops/deploy-check")
        .unwrap();
    assert!(failed.reason.contains("linked"), "{}", failed.reason);
    assert_eq!(fs::read_link(&reference).unwrap(), original);
    assert!(Store::new(library.root()).list(false).unwrap().is_empty());
    let linked = fixture.root.join("linked-guide");
    symlink(&guide, &linked).unwrap();
    assert!(
        skill_files(&linked)
            .unwrap_err()
            .to_string()
            .contains("regular folder")
    );
}
