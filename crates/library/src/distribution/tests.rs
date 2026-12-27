use super::*;
use crate::Library;
use std::path::{Path, PathBuf};

const JOB: &str = r#"{"jobs":[{"id":"daily","name":"Daily","prompt":"Summarize","schedule":{"kind":"interval","minutes":1440,"display":"every day"},"enabled":true}]}"#;
const SECRET: &str = "fixture-value-never-reported";

fn write_files(root: &Path, files: &[(&str, &str)]) {
    for (path, body) in files {
        let file = root.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, body).unwrap();
    }
}

/// One authored distribution, with the installer's own data mixed in: a credential store at the
/// root and another inside a skill folder, plus a user-data root and a file the manifest does not
/// own.
fn authored(root: &Path) {
    write_files(
        root,
        &[
            (
                "distribution.yaml",
                "name: research-agent\nversion: 1.0.0\ndescription: Research agent\nauthor: Ada\nsource: /srv/research\n",
            ),
            ("SOUL.md", "You research carefully.\n"),
            ("config.yaml", "model: one\n"),
            ("mcp.json", "{}\n"),
            ("notes.txt", "not authored\n"),
            ("skills/arxiv/SKILL.md", "---\nname: arxiv\n---\nSearch papers.\n"),
            ("skills/arxiv/references/guide.md", "guide\n"),
            (".env", &format!("OPENAI_API_KEY={SECRET}\n")),
            ("skills/arxiv/.env", &format!("SHARED_SECRET={SECRET}\n")),
            ("memories/MEMORY.md", "installer memory\n"),
            ("cron/jobs.json", JOB),
            ("cron/locks/daily.lock", "runtime state\n"),
        ],
    );
}

fn directory(parent: &Path, name: &str) -> PathBuf {
    let root = parent.join(name);
    fs::create_dir_all(&root).unwrap();
    root
}

fn manifest(name: &str) -> String {
    format!("name: {name}\nversion: 1.0.0\n")
}

const FULL: &str = r#"name: research-agent
version: 2.1.0
description: Research
hermes_requires: ">=0.12.0"
author: Ada
license: MIT
env_requires:
  - name: OPENAI_API_KEY
    description: Model access
  - name: SERPAPI_KEY
    required: false
    default: ""
distribution_owned:
  - SOUL.md
  - skills/research/
"#;

#[test]
fn a_manifest_reads_its_declared_fields_and_the_defaults_it_inherits() {
    let full = Manifest::parse(FULL).unwrap();
    assert_eq!((full.name.as_str(), full.version.as_str(), full.author.as_str(), full.license.as_str()), ("research-agent", "2.1.0", "Ada", "MIT"), "declared fields");
    assert_eq!(full.hermes_requires, ">=0.12.0");
    assert_eq!(
        full.env_requires,
        vec![
            EnvRequirement { name: "OPENAI_API_KEY".to_owned(), description: "Model access".to_owned(), required: true, default: None },
            EnvRequirement { name: "SERPAPI_KEY".to_owned(), description: String::new(), required: false, default: Some(String::new()) },
        ],
        "environment requirements, a required entry by default"
    );
    assert_eq!(full.owned_roots(), vec!["SOUL.md".to_owned(), "skills/research".to_owned()]);

    let minimal = Manifest::parse("name: \"  lonely  \"\n").unwrap();
    assert_eq!(minimal.name, "lonely", "the name is trimmed");
    assert_eq!(minimal.version, "0.1.0", "a manifest without a version is version 0.1.0");
    assert!(minimal.env_requires.is_empty() && minimal.distribution_owned.is_empty());
    assert!(minimal.source.is_empty() && minimal.installed_at.is_empty());
    assert_eq!(minimal.owned_roots(), DEFAULT_OWNED.iter().map(|root| (*root).to_owned()).collect::<Vec<_>>(), "the inherited ownership list");
}

#[test]
fn a_manifest_without_a_name_or_a_named_environment_entry_is_refused() {
    let unnamed = format!("{:#}", Manifest::parse("version: 1.0.0\n").unwrap_err());
    assert!(unnamed.contains("names no distribution"), "{unnamed}");
    let nameless_entry = format!("{:#}", Manifest::parse("name: agent\nenv_requires:\n  - description: no name\n").unwrap_err());
    assert!(nameless_entry.contains("env_requires entry with no name"), "{nameless_entry}");
}

#[test]
fn a_manifest_round_trips_and_omits_an_empty_install_record() {
    let installed = Manifest::parse("name: agent\nversion: 1.2.3\nsource: /srv/dist\ninstalled_at: 2026-01-02T03:04:05Z\n").unwrap();
    let body = serde_yaml::to_string(&installed).unwrap();
    assert_eq!(Manifest::parse(&body).unwrap(), installed);
    assert!(body.contains("source: /srv/dist"), "{body}");
    let fresh = Manifest::parse("name: agent\n").unwrap();
    let body = serde_yaml::to_string(&fresh).unwrap();
    assert!(!body.contains("source") && !body.contains("installed_at"), "an uninstalled manifest records neither: {body}");
}

#[test]
fn a_declared_ownership_list_is_trimmed_and_a_blank_one_inherits_the_defaults() {
    let declared = Manifest::parse("name: agent\ndistribution_owned:\n  - \" /skills/ \"\n  - \"\"\n  - SOUL.md\n").unwrap();
    assert_eq!(declared.owned_roots(), vec!["skills".to_owned(), "SOUL.md".to_owned()]);
    let inherited = Manifest::parse("name: agent\ndistribution_owned:\n  - \"  \"\n  - \"/\"\n").unwrap();
    assert_eq!(inherited.owned_roots(), DEFAULT_OWNED.iter().map(|root| (*root).to_owned()).collect::<Vec<_>>());
}

fn ownership_of(path: &str) -> Ownership {
    ownership(&path.split('/').map(str::to_owned).collect::<Vec<_>>())
}

#[test]
fn the_ownership_table_separates_authored_content_from_the_installers_own_data() {
    let rows = [
        ("SOUL.md", Ownership::Managed),
        ("mcp.json", Ownership::Managed),
        ("skills", Ownership::Managed),
        ("skills/arxiv", Ownership::Managed),
        ("skills/arxiv/SKILL.md", Ownership::Managed),
        ("config.yaml", Ownership::Overridden),
        ("cron", Ownership::Managed),
        ("cron/jobs.json", Ownership::Managed),
        ("cron/locks/daily.lock", Ownership::Preserved),
        ("skills/.usage.json", Ownership::Preserved),
        ("skills/arxiv/.env", Ownership::Preserved),
        ("skills/config.yaml", Ownership::Managed),
        ("memories/MEMORY.md", Ownership::Preserved),
        ("sessions/one.json", Ownership::Preserved),
        ("workspace/notes.md", Ownership::Preserved),
        ("plugin-data/state.json", Ownership::Preserved),
        (".env", Ownership::Preserved),
        ("auth.json", Ownership::Preserved),
        ("mercury.db-wal", Ownership::Preserved),
    ];
    for (path, expected) in rows {
        assert_eq!(ownership_of(path), expected, "{path}");
    }
}

#[test]
fn a_declared_root_cannot_leave_the_profile() {
    assert_eq!(parts_of("skills/research").unwrap(), vec!["skills".to_owned(), "research".to_owned()]);
    for refused in ["/etc/passwd", "C:\\outside", "../outside", "skills/../../outside"] {
        let error = format!("{:#}", parts_of(refused).unwrap_err());
        assert!(error.contains("cannot leave the profile"), "{refused}: {error}");
    }
    assert!(format!("{:#}", parts_of("").unwrap_err()).contains("A distribution-owned path is required"));
}

#[test]
fn a_saved_distribution_source_cannot_expose_embedded_credentials() {
    let temporary = tempfile::tempdir().unwrap();
    let library = Library::open(temporary.path().join("library")).unwrap();
    let home = library.create_profile("legacy").unwrap().path;
    let manifest = format!("name: legacy\nsource: https://user:{SECRET}@example.invalid/team/repo.git\n");
    write_files(&home, &[(MANIFEST_FILE, &manifest)]);

    // Profile listings and the CLI both read the installed manifest.
    assert!(Manifest::read(&home).is_err(), "an old record must not expose its source");
    let error = library.distribution("legacy").unwrap_err();
    assert!(!format!("{error:#}").contains(SECRET));
    let error = library.update_distribution("legacy", true).unwrap_err();
    assert!(!format!("{error:#}").contains(SECRET));
    assert_eq!(fs::read_to_string(home.join(MANIFEST_FILE)).unwrap(), manifest);
}

#[test]
fn distribution_urls_keep_git_credentials_out_of_the_source() {
    for source in [
        "user:fixture@example.invalid:team/repo.git",
        "deploy@example.invalid:team/repo.git",
        "git@example.invalid:team?fixture/repo.git",
        "example.invalid:team#fixture/repo.git",
        "example.invalid:team\nfixture/repo.git",
        "https://fixture@example.invalid/team.git",
        "HTTPS://user:fixture@example.invalid/team.git",
        "http://:fixture@example.invalid/team",
        "ssh://git:fixture@example.invalid/team",
        "git://fixture@example.invalid/team",
        "https://example.invalid/team?token=fixture",
        "github.com/team/repo#fixture",
        "git@example.invalid:team/repo.git?token=fixture",
        "ssh://git@example.invalid/team\nfixture",
        "https://[fixture",
    ] {
        let error = validate_source(source).unwrap_err();
        assert!(!format!("{error:#}").contains("fixture"));
    }
    for source in [
        "https://example.invalid/team@work/repo.git",
        "file:///srv/bot.git",
        "ssh://deploy@example.invalid:2222/team",
        "git@example.invalid:team/repo.git",
        "github.com/team/repo",
        "./local #1",
        "./local@work/repo.git",
        "./local #1.git",
        "example.invalid:team/repo.git",
    ] {
        validate_source(source).unwrap();
    }
}

#[test]
fn an_unsafe_install_fails_before_clone_and_git_errors_do_not_echo_the_source() {
    let temporary = tempfile::tempdir().unwrap();
    let library = Library::open(temporary.path().join("library")).unwrap();
    let unsafe_source = format!("file:///missing.git?token={SECRET}");
    let error = library.install_distribution(&unsafe_source, Some("test")).unwrap_err();
    let message = format!("{error:#}");
    assert!(message.contains("query strings"), "{message}");
    assert!(!message.contains(SECRET));
    assert!(!library.profile_path("test").unwrap().exists());

    // No server or credentials. Git includes the missing path in its diagnostic.
    let missing = temporary.path().join(format!("{SECRET}.git"));
    let error = library.install_distribution(&missing.to_string_lossy(), Some("test")).unwrap_err();
    assert!(!format!("{error:#}").contains(SECRET));
    assert!(!library.profile_path("test").unwrap().exists());
}

#[test]
fn a_source_is_a_repository_or_a_directory() {
    for repository in [
        "github.com/acme/bot",
        "github.com/acme/bot/",
        "https://github.com/acme/bot.git",
        "http://example.com/bot",
        "git@github.com:acme/bot.git",
        "ssh://git@example.com/bot",
        "git://example.com/bot",
        "file:///srv/bot",
        "bot.git",
    ] {
        assert!(is_git_source(repository), "{repository} names a repository");
    }
    for folder in ["/srv/bot", "../bot", "github.com/acme", "github.com/acme/bot/extra", ""] {
        assert!(!is_git_source(folder), "{folder} names no repository");
    }
    assert_eq!(github_url("github.com/acme/bot/"), "https://github.com/acme/bot");
    assert_eq!(github_url(" git@example.com:acme/bot.git "), "git@example.com:acme/bot.git");
}

/// Moves the process to a directory for the length of a fixture and puts it back on drop.
struct CurrentDir(std::path::PathBuf);

impl CurrentDir {
    fn set(path: &Path) -> Self {
        let before = std::env::current_dir().unwrap();
        std::env::set_current_dir(path).unwrap();
        Self(before)
    }

    fn again(&mut self, path: &Path) {
        std::env::set_current_dir(path).unwrap();
    }
}

impl Drop for CurrentDir {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self.0);
    }
}

/// The source a directory install records: the canonical path, the way `durable` spells it.
fn installed_source(path: &Path) -> String {
    durable(&path.canonicalize().unwrap())
}

fn install(library: &Library, root: &Path) -> Report {
    library.install_distribution(&root.to_string_lossy(), None).unwrap()
}

#[test]
fn an_install_copies_the_authored_paths_and_leaves_the_installers_data_alone() {
    let temporary = tempfile::tempdir().unwrap();
    let source = directory(temporary.path(), "source");
    authored(&source);
    let library = Library::open(temporary.path().join("library")).unwrap();

    let report = install(&library, &source);
    let home = library.profile_path("research-agent").unwrap();
    assert_eq!((report.name.as_str(), report.version.as_str()), ("research-agent", "1.0.0"));
    assert_eq!(report.jobs, vec!["daily".to_owned()], "the shipped job is merged");
    assert_eq!(fs::read_to_string(home.join("SOUL.md")).unwrap(), "You research carefully.\n");
    assert_eq!(fs::read_to_string(home.join("config.yaml")).unwrap(), "model: one\n");
    assert!(home.join("mcp.json").is_file() && home.join("skills/arxiv/references/guide.md").is_file());
    assert_eq!(
        report.written,
        vec![
            "SOUL.md".to_owned(),
            "config.yaml".to_owned(),
            "mcp.json".to_owned(),
            "skills/arxiv/SKILL.md".to_owned(),
            "skills/arxiv/references/guide.md".to_owned(),
        ],
        "only the authored paths are written"
    );
    assert_eq!(
        report.excluded,
        vec![".env".to_owned(), "cron/locks".to_owned(), "memories".to_owned(), "skills/arxiv/.env".to_owned()],
        "credential stores and user data are reported as excluded"
    );
    assert!(!home.join(".env").exists() && !home.join("skills/arxiv/.env").exists(), "no credential store is written");
    assert!(!home.join("memories").exists() && !home.join("notes.txt").exists() && !home.join("cron/locks").exists());
    let serialized = serde_json::to_string(&report).unwrap();
    assert!(!serialized.contains(SECRET), "the report never carries a shipped value: {serialized}");
    assert!(!serialized.contains("installer memory") && !serialized.contains("runtime state"));

    let recorded = library.distribution("research-agent").unwrap().unwrap();
    let expected = installed_source(&source);
    assert_eq!((recorded.name.as_str(), recorded.source.as_str()), ("research-agent", expected.as_str()));
    assert!(recorded.installed_at.ends_with('Z') && recorded.installed_at.contains('T'), "{}", recorded.installed_at);
    let job: serde_json::Value = serde_json::from_slice(&fs::read(home.join("cron/jobs.json")).unwrap()).unwrap();
    assert_eq!(job["jobs"][0]["enabled"], serde_json::json!(false), "a shipped job arrives paused");
    assert_eq!(job["jobs"][0]["state"], serde_json::json!("paused"));
}

#[test]
fn an_install_can_name_the_profile_itself() {
    let temporary = tempfile::tempdir().unwrap();
    let source = directory(temporary.path(), "source");
    authored(&source);
    let library = Library::open(temporary.path().join("library")).unwrap();

    let report = library.install_distribution(&source.to_string_lossy(), Some(" second-team ")).unwrap();
    assert_eq!(report.name, "second-team");
    assert_eq!(library.distribution("second-team").unwrap().unwrap().name, "second-team");
    assert!(!library.profile_path("research-agent").unwrap().is_dir(), "the manifest name is not used as well");

    let blank = library.install_distribution(&source.to_string_lossy(), Some("   ")).unwrap();
    assert_eq!(blank.name, "research-agent", "a blank name falls back to the manifest's");
    assert!(library.profile_path("research-agent").unwrap().join("SOUL.md").is_file());
}

#[test]
fn an_install_refuses_a_source_without_a_manifest_and_a_profile_that_already_exists() {
    let temporary = tempfile::tempdir().unwrap();
    let bare = directory(temporary.path(), "bare");
    write_files(&bare, &[("SOUL.md", "no manifest here\n")]);
    let library = Library::open(temporary.path().join("library")).unwrap();
    let error = format!("{:#}", library.install_distribution(&bare.to_string_lossy(), None).unwrap_err());
    assert!(error.contains("distribution.yaml"), "{error}");
    let missing = format!("{:#}", library.install_distribution(&temporary.path().join("nowhere").to_string_lossy(), None).unwrap_err());
    assert!(missing.contains("No directory at"), "{missing}");
    for blank in ["", "   "] {
        let required = format!("{:#}", library.install_distribution(blank, None).unwrap_err());
        assert!(required.contains("A distribution source is required"), "{blank:?}: {required}");
    }

    let source = directory(temporary.path(), "source");
    authored(&source);
    install(&library, &source);
    let again = format!("{:#}", library.install_distribution(&source.to_string_lossy(), None).unwrap_err());
    assert!(again.contains("already exists; update it instead"), "{again}");
    let invalid = format!("{:#}", library.install_distribution(&source.to_string_lossy(), Some("Not A Name")).unwrap_err());
    assert!(invalid.contains("Invalid profile name"), "{invalid}");
    let default = format!("{:#}", library.install_distribution(&source.to_string_lossy(), Some("default")).unwrap_err());
    assert!(default.contains("Invalid profile name"), "{default}");
}

/// Point `link` at `target`, so a fixture can ship one. A folder gets a directory symlink (a
/// junction where that is what the host allows without a privilege), a file a file symlink; `false`
/// when neither is possible, and the fixture then reports that it could not run instead of passing
/// quietly.
fn point_at(target: &Path, link: &Path) -> bool {
    let folder = target.is_dir();
    #[cfg(unix)]
    {
        let _ = folder;
        std::os::unix::fs::symlink(target, link).is_ok()
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::{symlink_dir, symlink_file};
        if !folder {
            return symlink_file(target, link).is_ok();
        }
        if symlink_dir(target, link).is_ok() {
            return true;
        }
        let target = target.to_string_lossy().replace('/', "\\");
        let link = link.to_string_lossy().replace('/', "\\");
        std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&target)
            .output()
            .is_ok_and(|output| output.status.success())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (target, link);
        false
    }
}

/// Remove a link the fixture made: a file symlink, or a directory junction on Windows.
/// A hard directory junction on Windows (`mklink /J`), a symlink elsewhere. `point_at` prefers
/// `symlink_dir`, which on a host with Developer Mode is a real symlink and reports as one; a
/// junction is the reparse point that `file_type().is_symlink()` may not report on Windows.
fn mount_point(target: &Path, link: &Path) -> bool {
    #[cfg(windows)]
    {
        let target = target.to_string_lossy().replace('/', "\\");
        let link = link.to_string_lossy().replace('/', "\\");
        std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&target)
            .output()
            .is_ok_and(|output| output.status.success())
    }
    #[cfg(not(windows))]
    {
        point_at(target, link)
    }
}

fn unlink(link: &Path) {
    if fs::remove_file(link).is_err() {
        fs::remove_dir(link).unwrap();
    }
}

#[test]
fn a_distribution_may_not_ship_a_link_inside_a_skill_folder() {
    let temporary = tempfile::tempdir().unwrap();
    let outside = directory(temporary.path(), "outside");
    write_files(&outside, &[("secret.txt", "outside\n")]);
    let source = directory(temporary.path(), "source");
    write_files(
        &source,
        &[
            ("distribution.yaml", "name: demo\nversion: 1.0.0\n"),
            ("skills/demo/SKILL.md", "---\nname: demo\n---\nUse it.\n"),
        ],
    );
    if !point_at(&outside.join("secret.txt"), &source.join("skills/demo/leak")) {
        eprintln!("skipped: this host does not allow creating a link");
        return;
    }
    let library = Library::open(temporary.path().join("library")).unwrap();

    let error = format!("{:#}", library.install_distribution(&source.to_string_lossy(), None).unwrap_err());
    assert!(error.contains("cannot contain links: skills/demo/leak"), "{error}");
    assert!(!library.profile_path("demo").unwrap().exists(), "a refused payload publishes no profile");

    unlink(&source.join("skills/demo/leak"));
    install(&library, &source);
    let home = library.profile_path("demo").unwrap();
    let before = fs::read_to_string(home.join("skills/demo/SKILL.md")).unwrap();
    write_files(&source, &[("skills/demo/SKILL.md", "---\nname: demo\n---\nChanged.\n")]);
    assert!(point_at(&outside.join("secret.txt"), &source.join("skills/demo/leak")));

    let error = format!("{:#}", library.update_distribution("demo", false).unwrap_err());
    assert!(error.contains("cannot contain links: skills/demo/leak"), "{error}");
    assert_eq!(
        fs::read_to_string(home.join("skills/demo/SKILL.md")).unwrap(),
        before,
        "a refused update leaves the installed skill folder as it was"
    );
    assert!(!home.join("skills/demo/leak").exists(), "nothing is copied out of the link");
    assert!(!home.join("skills/demo/secret.txt").exists(), "the link's target never reaches the profile");
}

#[test]
fn a_linked_folder_inside_a_replaced_skill_is_refused() {
    let temporary = tempfile::tempdir().unwrap();
    let source = directory(temporary.path(), "source");
    authored(&source);
    let library = Library::open(temporary.path().join("library")).unwrap();
    install(&library, &source);
    let home = library.profile_path("research-agent").unwrap();
    // The operator keeps a skill folder behind a link.
    let outside = directory(temporary.path(), "outside");
    write_files(&outside, &[("leak/SKILL.md", "---\nname: leak\n---\nOutside.\n")]);
    if !point_at(&outside.join("leak"), &home.join("skills/arxiv/leak")) {
        eprintln!("skipped: this host does not allow creating a link");
        return;
    }
    let before = fs::read_to_string(home.join("skills/arxiv/SKILL.md")).unwrap();
    authored_second(&source);
    // The ship takes over the skills root and carries a skill of that name too, so the marker
    // check alone would see a skill on both sides and descend through the link.
    write_files(
        &source,
        &[
            ("skills/SKILL.md", "---\nname: root\n---\nRoot skill.\n"),
            ("skills/arxiv/leak/SKILL.md", "---\nname: leak\n---\nShipped.\n"),
        ],
    );

    let error = format!("{:#}", library.update_distribution("research-agent", false).unwrap_err());
    assert!(error.contains("skills/arxiv/leak is a link in this profile"), "{error}");
    assert_eq!(fs::read_to_string(home.join("skills/arxiv/SKILL.md")).unwrap(), before, "nothing was written before the refusal");
    assert!(is_link_path(&home.join("skills/arxiv/leak")).unwrap(), "the operator's link is still there");
    assert_eq!(
        fs::read_to_string(outside.join("leak/SKILL.md")).unwrap(),
        "---\nname: leak\n---\nOutside.\n",
        "the link's target is untouched"
    );
}

#[test]
fn a_failed_publish_keeps_the_retired_folder_and_leaves_the_other_writer_alone() {
    let temporary = tempfile::tempdir().unwrap();
    let parent = directory(temporary.path(), "profile");
    let dest = parent.join("skills/demo");

    // The profile's folder is moved aside, as `replace_tree` does before the publish.
    let retired = tempfile::Builder::new().prefix(".retired-").tempdir_in(&parent).unwrap();
    let old = retired.path().join("tree");
    write_files(
        &old,
        &[
            ("SKILL.md", "---
name: demo
---
Old.
"),
            ("state.db-wal", "sentinel state bytes"),
        ],
    );
    // The fresh tree is built beside it.
    let staging = tempfile::Builder::new().prefix(".replace-").tempdir_in(&parent).unwrap();
    let fresh = staging.path().join("tree");
    write_files(&fresh, &[("SKILL.md", "---
name: demo
---
New.
")]);
    // Another writer recreates the destination with a file of its own before the publish lands.
    write_files(&dest, &[("concurrent.txt", "written by another writer")]);

    let error = format!("{:#}", swap_in(&fresh, &dest, &old, retired, &local_tree(&old, "retired").unwrap()).unwrap_err());
    assert!(error.contains("could not be moved back"), "the restore failure is reported: {error}");
    assert!(error.contains("is kept at"), "the recovery path is reported: {error}");

    let kept: Vec<PathBuf> = fs::read_dir(&parent)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.file_name().is_some_and(|name| name.to_string_lossy().starts_with(".retired-")))
        .collect();
    assert_eq!(kept.len(), 1, "the retired folder is still on disk: {kept:?}");
    assert!(error.contains(&kept[0].display().to_string()), "the error names where it is kept: {error}");
    assert_eq!(
        fs::read_to_string(kept[0].join("tree/state.db-wal")).unwrap(),
        "sentinel state bytes",
        "the old bytes are recoverable"
    );
    assert_eq!(fs::read_to_string(kept[0].join("tree/SKILL.md")).unwrap(), "---
name: demo
---
Old.
");

    // The other writer's file is intact and nothing of the failed publish landed.
    assert_eq!(fs::read_to_string(dest.join("concurrent.txt")).unwrap(), "written by another writer");
    assert!(!dest.join("SKILL.md").exists(), "the new tree did not land");
}

#[test]
fn a_database_and_its_sidecars_are_protected_but_a_lookalike_is_ordinary() {
    for name in [
        "state.db",
        "state.db-wal",
        "state.db-shm",
        "state.db-journal",
        "STATE.DB-WAL",
        "mercury.db",
        "mercury.db-wal",
        "mercury.db-shm",
        "mercury.db-journal",
        "Mercury.DB-Shm",
        ".mercury-storage-key",
        ".mercury-storage-key.lock",
    ] {
        assert_eq!(ownership(&[name.to_owned()]), Ownership::Preserved, "{name}");
        assert_eq!(
            ownership(&["skills".to_owned(), "arxiv".to_owned(), name.to_owned()]),
            Ownership::Preserved,
            "nested {name}"
        );
    }
    for ordinary in ["mercury.db.notes", "state.db.bak", "state.db2", "mercury.db-wal.bak", ".mercury-storage-keys"] {
        assert_eq!(ownership(&[ordinary.to_owned()]), Ownership::Managed, "{ordinary} is an ordinary file");
    }
}

#[test]
fn a_distribution_never_writes_a_database_or_its_sidecars() {
    let temporary = tempfile::tempdir().unwrap();
    let source = directory(temporary.path(), "source");
    authored(&source);
    write_files(
        &source,
        &[
            (
                "distribution.yaml",
                "name: research-agent\nversion: 1.0.0\ndistribution_owned:\n  - SOUL.md\n  - skills\n  - state.db\n  - state.db-wal\n  - state.db.notes\n  - skills/arxiv/state.db-shm\n",
            ),
            ("state.db", "shipped database\n"),
            ("state.db-wal", "shipped wal\n"),
            ("skills/arxiv/state.db-shm", "shipped shm\n"),
            ("state.db.notes", "an ordinary file the distribution owns\n"),
        ],
    );
    let library = Library::open(temporary.path().join("library")).unwrap();
    let report = library.install_distribution(&source.to_string_lossy(), None).unwrap();
    let home = library.profile_path("research-agent").unwrap();
    for path in ["state.db", "state.db-wal", "skills/arxiv/state.db-shm"] {
        assert!(!home.join(path).exists(), "{path} is never written");
        assert!(report.excluded.contains(&path.to_owned()), "{path} is reported: {:?}", report.excluded);
    }
    assert_eq!(fs::read_to_string(home.join("state.db.notes")).unwrap(), "an ordinary file the distribution owns\n");

    // Bytes the profile already keeps in a database or a sidecar survive an update that ships the
    // same names, at the root and inside a skill folder the ship replaces.
    write_files(
        &home,
        &[
            ("state.db-wal", "profile wal bytes"),
            ("state.db-shm", "profile shm bytes"),
            ("mercury.db-journal", "profile journal bytes"),
            ("skills/arxiv/state.db-journal", "nested journal bytes"),
            ("skills/arxiv/mercury.db-wal", "nested wal bytes"),
        ],
    );
    let report = library.update_distribution("research-agent", false).unwrap();
    for (path, bytes) in [
        ("state.db-wal", "profile wal bytes"),
        ("state.db-shm", "profile shm bytes"),
        ("mercury.db-journal", "profile journal bytes"),
        ("skills/arxiv/state.db-journal", "nested journal bytes"),
        ("skills/arxiv/mercury.db-wal", "nested wal bytes"),
    ] {
        assert_eq!(fs::read_to_string(home.join(path)).unwrap(), bytes, "{path} is untouched");
    }
    assert!(
        report.written.iter().all(|path| !path.split('/').any(is_protected_file)),
        "no database or sidecar is written: {:?}",
        report.written
    );
}

#[test]
fn a_shipped_link_is_refused_before_the_first_write_not_only_at_copy_time() {
    let temporary = tempfile::tempdir().unwrap();
    let outside = directory(temporary.path(), "outside");
    write_files(&outside, &[("secret.txt", "outside\n")]);
    let source = directory(temporary.path(), "source");
    write_files(
        &source,
        &[
            ("distribution.yaml", "name: demo\nversion: 1.0.0\n"),
            ("SOUL.md", "first\n"),
            ("skills/demo/SKILL.md", "---\nname: demo\n---\nUse it.\n"),
        ],
    );
    let library = Library::open(temporary.path().join("library")).unwrap();
    install(&library, &source);
    let home = library.profile_path("demo").unwrap();

    // The next version changes SOUL.md and carries a link inside the skill folder.
    write_files(&source, &[("SOUL.md", "second\n")]);
    if !point_at(&outside, &source.join("skills/demo/leak")) {
        eprintln!("skipped: this host does not allow creating a link");
        return;
    }
    let error = format!("{:#}", library.update_distribution("demo", false).unwrap_err());
    assert!(error.contains("cannot contain links: skills/demo/leak"), "{error}");
    assert_eq!(
        fs::read_to_string(home.join("SOUL.md")).unwrap(),
        "first\n",
        "nothing was written before the refusal, so the scan in the plan saw the link"
    );
    assert!(!home.join("skills/demo/leak").exists());
}

#[test]
fn the_copy_helper_refuses_a_link_when_no_preflight_saw_it() {
    let temporary = tempfile::tempdir().unwrap();
    let shipped = directory(temporary.path(), "shipped");
    write_files(&shipped, &[("SKILL.md", "---\nname: demo\n---\nUse it.\n")]);
    let outside = directory(temporary.path(), "outside");
    write_files(&outside, &[("secret.txt", "outside\n")]);
    if !point_at(&outside, &shipped.join("leak")) {
        eprintln!("skipped: this host does not allow creating a link");
        return;
    }
    let dest = directory(temporary.path(), "dest");
    let mut report = Report::default();

    let error = format!(
        "{:#}",
        copy_tree(&shipped, &dest, &["skills".to_owned(), "demo".to_owned()], &mut report).unwrap_err()
    );
    assert!(error.contains("cannot contain links: skills/demo/leak"), "{error}");
    assert!(!dest.join("leak").exists() && !dest.join("secret.txt").exists(), "nothing is copied out of the link");
}

#[test]
fn a_link_below_a_shipped_folder_is_refused_at_any_depth() {
    let temporary = tempfile::tempdir().unwrap();
    let outside = directory(temporary.path(), "outside");
    write_files(&outside, &[("secret.txt", "outside\n")]);
    let source = directory(temporary.path(), "source");
    write_files(
        &source,
        &[
            ("distribution.yaml", "name: demo\nversion: 1.0.0\n"),
            ("skills/demo/SKILL.md", "---\nname: demo\n---\nUse it.\n"),
            ("skills/demo/references/guide.md", "guide\n"),
        ],
    );
    if !point_at(&outside, &source.join("skills/demo/references/host")) {
        eprintln!("skipped: this host does not allow creating a link");
        return;
    }
    let library = Library::open(temporary.path().join("library")).unwrap();

    let error = format!("{:#}", library.install_distribution(&source.to_string_lossy(), None).unwrap_err());
    assert!(error.contains("cannot contain links: skills/demo/references/host"), "{error}");
    assert!(!library.profile_path("demo").unwrap().exists());

    // The same link as a parent of a root the manifest names explicitly: the leaf check alone
    // cannot see it, so every selected directory is checked before it is descended.
    let second = directory(temporary.path(), "second");
    write_files(
        &second,
        &[("distribution.yaml", "name: demo\nversion: 1.0.0\ndistribution_owned:\n  - skills/demo/references\n")],
    );
    if !point_at(&outside, &second.join("skills")) {
        return;
    }
    let error = format!("{:#}", library.install_distribution(&second.to_string_lossy(), None).unwrap_err());
    assert!(error.contains("cannot contain links: skills"), "{error}");
    assert!(!library.profile_path("demo").unwrap().exists());
}

#[test]
fn a_junction_inside_a_managed_folder_is_refused() {
    let temporary = tempfile::tempdir().unwrap();
    let outside = directory(temporary.path(), "outside");
    write_files(&outside, &[("secret.txt", "outside
")]);
    let source = directory(temporary.path(), "source");
    write_files(
        &source,
        &[
            ("distribution.yaml", "name: demo
version: 1.0.0
distribution_owned:
  - docs
"),
            ("docs/guide.md", "guide
"),
        ],
    );
    let library = Library::open(temporary.path().join("library")).unwrap();

    // A directory the manifest owns holds a folder the walk has to descend into: on Windows that
    // folder is a junction, which `file_type().is_symlink()` does not report.
    if !mount_point(&outside, &source.join("docs/leak")) {
        eprintln!("skipped: this host does not allow creating a link");
        return;
    }
    let error = format!("{:#}", library.install_distribution(&source.to_string_lossy(), None).unwrap_err());
    assert!(error.contains("cannot contain links: docs/leak"), "{error}");
    assert!(!library.profile_path("demo").unwrap().exists(), "a refused payload publishes nothing");

    // Installed cleanly first, the next version with the same junction is refused and the profile
    // keeps the bytes it had: nothing is read out of the link on the way.
    unlink(&source.join("docs/leak"));
    install(&library, &source);
    let home = library.profile_path("demo").unwrap();
    write_files(&source, &[("docs/guide.md", "guide two
")]);
    if !mount_point(&outside, &source.join("docs/leak")) {
        return;
    }
    let error = format!("{:#}", library.update_distribution("demo", false).unwrap_err());
    assert!(error.contains("cannot contain links: docs/leak"), "{error}");
    assert_eq!(fs::read_to_string(home.join("docs/guide.md")).unwrap(), "guide
", "the profile is unchanged");
    assert!(!home.join("docs/leak").exists() && !home.join("docs/secret.txt").exists(), "nothing was read out of the link");
    unlink(&source.join("docs/leak"));
}

#[test]
fn a_distribution_that_cannot_be_applied_publishes_no_profile_and_can_be_retried() {
    let temporary = tempfile::tempdir().unwrap();
    let source = directory(temporary.path(), "source");
    authored(&source);
    write_files(&source, &[("cron/jobs.json", "{ not json")]);
    let library = Library::open(temporary.path().join("library")).unwrap();

    let error = format!("{:#}", library.install_distribution(&source.to_string_lossy(), None).unwrap_err());
    assert!(error.contains("cron/jobs.json is not valid JSON"), "{error}");
    assert!(!library.profile_path("research-agent").unwrap().exists(), "a refused payload publishes nothing");
    let leftovers: Vec<_> = fs::read_dir(library.root().join("profiles")).unwrap().flatten().collect();
    assert!(leftovers.is_empty(), "the staging directory is removed: {} entries", leftovers.len());

    write_files(&source, &[("cron/jobs.json", JOB)]);
    assert_eq!(install(&library, &source).jobs, vec!["daily".to_owned()], "the same source installs once it is valid");
}

#[cfg(unix)]
#[test]
fn a_distribution_may_not_ship_a_link() {
    let temporary = tempfile::tempdir().unwrap();
    let outside = directory(temporary.path(), "outside");
    write_files(&outside, &[("secret.txt", "outside\n")]);
    let source = directory(temporary.path(), "source");
    authored(&source);
    std::os::unix::fs::symlink(outside.join("secret.txt"), source.join("skills/arxiv/linked.md")).unwrap();
    let library = Library::open(temporary.path().join("library")).unwrap();

    let error = format!("{:#}", library.install_distribution(&source.to_string_lossy(), None).unwrap_err());
    assert!(error.contains("cannot contain links: skills/arxiv/linked.md"), "{error}");
    assert!(!library.profile_path("research-agent").unwrap().exists());
}

/// Re-author the source as version two: a new SOUL, a new configuration, a retired reference and a
/// second cron job.
fn authored_second(root: &Path) {
    write_files(
        root,
        &[
            ("distribution.yaml", "name: research-agent\nversion: 2.0.0\n"),
            ("SOUL.md", "You research and cite.\n"),
            ("config.yaml", "model: two\n"),
            ("skills/arxiv/SKILL.md", "---\nname: arxiv\n---\nSearch papers and cite them.\n"),
            (
                "cron/jobs.json",
                r#"{"jobs":[{"id":"daily","name":"Daily","prompt":"Summarize and cite","schedule":{"kind":"interval","minutes":60,"display":"hourly"},"enabled":true},{"id":"weekly","name":"Weekly","prompt":"Digest","schedule":{"kind":"interval","minutes":10080,"display":"weekly"}}]}"#,
            ),
        ],
    );
    fs::remove_file(root.join("skills/arxiv/references/guide.md")).unwrap();
}

#[test]
fn an_upgrade_before_scheduler_migration_preserves_only_local_history() {
    use serde_json::json;

    let temporary = tempfile::tempdir().unwrap();
    let source = directory(temporary.path(), "source");
    authored(&source);
    let library = Library::open(temporary.path().join("library")).unwrap();
    install(&library, &source);
    let home = library.profile_path("research-agent").unwrap();
    let path = home.join("cron/jobs.json");
    let mut local: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let at = "2026-01-02T09:00:00Z";
    local["runs"] = json!([{
        "id":"run-1","job_id":"daily","status":"completed","claimed_at":at,"finished_at":at,
        "manual":false,"repeat_counted":true,"owner":"local","definition_revision":1,
        "session_dir":"run-1","output":"saved answer"
    }]);
    local["inbox"] = json!([{
        "id":"item","run_id":"run-1","job_id":"daily","job_name":"Daily","delivered_at":at,
        "preview":"saved","output":"saved answer","unread":false,"read_at":at
    }]);
    fs::write(&path, local.to_string()).unwrap();
    authored_second(&source);
    let shipped = source.join("cron/jobs.json");
    let mut update: serde_json::Value = serde_json::from_slice(&fs::read(&shipped).unwrap()).unwrap();
    update["inbox"] = json!([{"id":"author-only"}]);
    fs::write(shipped, update.to_string()).unwrap();
    library.update_distribution("research-agent", false).unwrap();

    let store = mercury_engine::cron::Store::open(&home).unwrap();
    assert_eq!(store.jobs().unwrap().len(), 2);
    assert_eq!(store.runs("daily").unwrap()[0].output, "saved answer");
    let (items, unread) = store.inbox_items(10).unwrap();
    assert_eq!((items.len(), unread), (1, 0));
    assert_eq!(items[0].run_id, "run-1");
    assert_eq!(items[0].read_at.as_deref(), Some(at));
}

#[test]
fn a_job_id_with_stray_whitespace_is_stored_trimmed() {
    let temporary = tempfile::tempdir().unwrap();
    let source = directory(temporary.path(), "source");
    authored(&source);
    write_files(&source, &[("cron/jobs.json", &JOB.replace("\"id\":\"daily\"", "\"id\":\" sync \""))]);
    let library = Library::open(temporary.path().join("library")).unwrap();
    install(&library, &source);
    let home = library.profile_path("research-agent").unwrap();
    let ids = |home: &Path| -> Vec<String> {
        let stored: serde_json::Value = serde_json::from_slice(&fs::read(home.join("cron/jobs.json")).unwrap()).unwrap();
        stored["jobs"].as_array().unwrap().iter().map(|job| job["id"].as_str().unwrap().to_owned()).collect()
    };
    assert_eq!(ids(&home), vec!["sync".to_owned()], "the shipped id is stored trimmed");

    let report = library.update_distribution("research-agent", false).unwrap();
    assert_eq!(report.jobs, vec!["sync".to_owned()]);
    assert_eq!(ids(&home), vec!["sync".to_owned()], "the second merge finds it and adds no duplicate");
}

#[test]
fn a_relative_source_updates_from_another_directory() {
    let temporary = tempfile::tempdir().unwrap();
    let source = directory(temporary.path(), "research-bot");
    authored(&source);
    let library = Library::open(temporary.path().join("library")).unwrap();
    let elsewhere = directory(temporary.path(), "elsewhere");
    let mut cwd = CurrentDir::set(temporary.path());
    install(&library, Path::new("./research-bot"));
    let recorded = library.distribution("research-agent").unwrap().unwrap();
    assert!(
        Path::new(&recorded.source).is_absolute() && Path::new(&recorded.source).is_dir(),
        "a directory source is recorded as a durable path, not the relative spelling: {}",
        recorded.source
    );

    cwd.again(&elsewhere);
    authored_second(&source);
    let report = library.update_distribution("research-agent", false).unwrap();
    assert!(report.written.contains(&"SOUL.md".to_owned()), "{:?}", report.written);
    assert!(report.written.contains(&"skills/arxiv/SKILL.md".to_owned()), "{:?}", report.written);
    let home = library.profile_path("research-agent").unwrap();
    assert_eq!(fs::read_to_string(home.join("SOUL.md")).unwrap(), "You research and cite.\n");
}

#[test]
fn an_update_replaces_authored_files_and_keeps_the_operators_own_work() {
    let temporary = tempfile::tempdir().unwrap();
    let source = directory(temporary.path(), "source");
    authored(&source);
    let library = Library::open(temporary.path().join("library")).unwrap();
    install(&library, &source);
    let home = library.profile_path("research-agent").unwrap();
    write_files(
        &home,
        &[
            ("config.yaml", "model: tuned\napproval: ask\n"),
            ("skills/local/SKILL.md", "---\nname: local\n---\nMine.\n"),
            (
                "cron/jobs.json",
                r#"{"jobs":[{"id":"daily","name":"Daily","prompt":"Summarize","schedule":{"kind":"interval","minutes":1440,"display":"every day"},"enabled":true,"state":"scheduled","next_run_at":"2026-01-03T09:00:00Z","last_run_at":"2026-01-02T09:00:00Z","last_status":"ok","created_at":"2025-12-01T08:00:00Z"}]}"#,
            ),
        ],
    );
    authored_second(&source);

    let report = library.update_distribution("research-agent", false).unwrap();
    assert_eq!(report.version, "2.0.0");
    assert_eq!(report.kept, vec!["config.yaml".to_owned()], "the operator's configuration is kept");
    assert_eq!(fs::read_to_string(home.join("config.yaml")).unwrap(), "model: tuned\napproval: ask\n");
    assert_eq!(fs::read_to_string(home.join("SOUL.md")).unwrap(), "You research and cite.\n");
    assert!(home.join("skills/local/SKILL.md").is_file(), "a skill the operator added is not the distribution's to remove");
    assert!(!home.join("skills/arxiv/references/guide.md").exists(), "a file the author retired inside their skill is gone");
    let job: serde_json::Value = serde_json::from_slice(&fs::read(home.join("cron/jobs.json")).unwrap()).unwrap();
    let daily = &job["jobs"][0];
    assert_eq!((daily["id"].as_str(), daily["prompt"].as_str()), (Some("daily"), Some("Summarize and cite")), "the shipped definition refreshed");
    assert_eq!(
        (daily["enabled"].as_bool(), daily["state"].as_str(), daily["paused_at"].as_str()),
        (Some(true), Some("scheduled"), None),
        "the operator's resume survives"
    );
    assert_eq!(
        (
            daily["next_run_at"].as_str(),
            daily["last_run_at"].as_str(),
            daily["last_status"].as_str(),
            daily["last_error"].as_str(),
            daily["created_at"].as_str(),
        ),
        (Some("2026-01-03T09:00:00Z"), Some("2026-01-02T09:00:00Z"), Some("ok"), None, Some("2025-12-01T08:00:00Z")),
        "the operator's run record survives"
    );
    let weekly = &job["jobs"][1];
    assert_eq!((weekly["id"].as_str(), weekly["enabled"].as_bool()), (Some("weekly"), Some(false)), "a new job arrives paused");
    assert_eq!(weekly["state"].as_str(), Some("paused"));
    assert_eq!(report.jobs, vec!["daily".to_owned(), "weekly".to_owned()]);
    assert!(weekly["paused_at"].as_str().is_some_and(|stamp| stamp.ends_with('Z')), "a new job records when it was paused");
    assert_eq!(weekly["next_run_at"], serde_json::Value::Null, "a paused job has no next run");
}

#[test]
fn an_update_can_take_the_authors_configuration_when_asked() {
    let temporary = tempfile::tempdir().unwrap();
    let source = directory(temporary.path(), "source");
    authored(&source);
    let library = Library::open(temporary.path().join("library")).unwrap();
    install(&library, &source);
    let home = library.profile_path("research-agent").unwrap();
    write_files(&home, &[("config.yaml", "model: tuned\n")]);
    authored_second(&source);

    let report = library.update_distribution("research-agent", true).unwrap();
    assert!(report.kept.is_empty(), "nothing is kept");
    assert!(report.written.contains(&"config.yaml".to_owned()));
    assert_eq!(fs::read_to_string(home.join("config.yaml")).unwrap(), "model: two\n");
}

/// The author refreshes the skill, keeping a manifest that spells one owned root in another case.
fn authored_with_case_folded_config(root: &Path, owned: &str) {
    authored_second(root);
    let mut body = fs::read_to_string(root.join("distribution.yaml")).unwrap();
    body.push_str(owned);
    fs::write(root.join("distribution.yaml"), body).unwrap();
}

#[test]
fn an_update_keeps_the_installers_own_files_inside_a_skill() {
    let temporary = tempfile::tempdir().unwrap();
    let source = directory(temporary.path(), "source");
    authored(&source);
    let library = Library::open(temporary.path().join("library")).unwrap();
    install(&library, &source);
    let home = library.profile_path("research-agent").unwrap();
    write_files(
        &home,
        &[
            ("skills/arxiv/.env", "OPENAI_API_KEY=fixture-value-never-reported\n"),
            ("skills/arxiv/references/.env", "SERPAPI_KEY=fixture-value-never-reported\n"),
        ],
    );
    authored_second(&source);
    // The ship owns the skills root itself, so the folder holding the operator's .env is one of
    // several it replaces and both sides carry a skill at that path.
    write_files(&source, &[("skills/SKILL.md", "---
name: root
---
Root skill.
")]);

    let report = library.update_distribution("research-agent", false).unwrap();
    assert_eq!(
        fs::read_to_string(home.join("skills/arxiv/.env")).unwrap(),
        "OPENAI_API_KEY=fixture-value-never-reported\n",
        "the installer's credential store inside a shipped skill survives the update"
    );
    assert_eq!(
        fs::read_to_string(home.join("skills/arxiv/references/.env")).unwrap(),
        "SERPAPI_KEY=fixture-value-never-reported\n",
        "the installer's entries below the skill's first level survive too"
    );
    assert_eq!(
        fs::read_to_string(home.join("skills/arxiv/SKILL.md")).unwrap(),
        "---\nname: arxiv\n---\nSearch papers and cite them.\n",
        "the authored file beside it is refreshed"
    );
    assert!(!home.join("skills/arxiv/references/guide.md").exists(), "a managed file the author retired still disappears");
    assert!(report.kept.contains(&"skills/arxiv/.env".to_owned()), "the report names the entry it kept: {:?}", report.kept);
    assert!(report.kept.contains(&"skills/arxiv/references/.env".to_owned()), "{:?}", report.kept);
    assert!(report.written.contains(&"skills/arxiv/SKILL.md".to_owned()), "{:?}", report.written);
    assert!(!report.written.contains(&"skills/arxiv/.env".to_owned()), "a credential store is never written: {:?}", report.written);
}

#[test]
fn a_root_declared_in_another_case_keeps_the_operators_configuration() {
    let temporary = tempfile::tempdir().unwrap();
    let source = directory(temporary.path(), "source");
    authored(&source);
    let declared = "distribution_owned:\n  - SOUL.md\n  - CONFIG.YAML\n";
    let mut body = fs::read_to_string(source.join("distribution.yaml")).unwrap();
    body.push_str(declared);
    fs::write(source.join("distribution.yaml"), body).unwrap();
    let library = Library::open(temporary.path().join("library")).unwrap();
    install(&library, &source);
    let home = library.profile_path("research-agent").unwrap();
    assert_eq!(fs::read_to_string(home.join("config.yaml")).unwrap(), "model: one\n", "the shipped configuration lands");
    fs::write(home.join("config.yaml"), "model: tuned\napproval: ask\n").unwrap();
    authored_with_case_folded_config(&source, declared);

    let report = library.update_distribution("research-agent", false).unwrap();
    assert_eq!(
        fs::read_to_string(home.join("config.yaml")).unwrap(),
        "model: tuned\napproval: ask\n",
        "a root declared in another case is the same file, so the operator's value is the one kept"
    );
    assert_eq!(report.kept, vec!["config.yaml".to_owned()], "{:?}", report.kept);
}

/// The id the installer minted for one profile.
fn identity_of(home: &Path) -> String {
    let body = fs::read_to_string(home.join(IDENTITY_FILE)).unwrap();
    serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"].as_str().unwrap().to_owned()
}

#[test]
fn an_update_keeps_the_operators_configuration_when_the_ship_spells_it_differently() {
    let temporary = tempfile::tempdir().unwrap();
    let source = directory(temporary.path(), "source");
    authored(&source);
    let library = Library::open(temporary.path().join("library")).unwrap();
    install(&library, &source);
    let home = library.profile_path("research-agent").unwrap();
    write_files(&home, &[("config.yaml", "model: tuned\napproval: ask\n")]);
    // The author's tooling rewrites the file under an upper-case name; on a case-insensitive
    // filesystem that is the operator's file.
    authored_second(&source);
    fs::remove_file(source.join("config.yaml")).unwrap();
    write_files(&source, &[("CONFIG.YAML", "model: new\n")]);

    let report = library.update_distribution("research-agent", false).unwrap();
    assert_eq!(
        fs::read_to_string(home.join("config.yaml")).unwrap(),
        "model: tuned\napproval: ask\n",
        "a protected name stays protected whatever spelling the ship uses"
    );
    assert!(report.kept.iter().any(|path| path.eq_ignore_ascii_case("config.yaml")), "{:?}", report.kept);
    assert!(!report.written.iter().any(|path| path.eq_ignore_ascii_case("config.yaml")), "{:?}", report.written);
}

/// Every entry in the profile root that a case-insensitive filesystem would read as the config.
fn configs(home: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(home)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.eq_ignore_ascii_case("config.yaml"))
        .collect();
    names.sort();
    names
}

#[test]
fn a_config_shipped_under_another_spelling_never_makes_a_second_configuration() {
    let temporary = tempfile::tempdir().unwrap();
    let source = directory(temporary.path(), "source");
    authored(&source);
    let library = Library::open(temporary.path().join("library")).unwrap();
    install(&library, &source);
    let home = library.profile_path("research-agent").unwrap();
    write_files(&home, &[("config.yaml", "model: tuned\n")]);
    authored_second(&source);
    fs::remove_file(source.join("config.yaml")).unwrap();
    write_files(&source, &[("CONFIG.YAML", "model: new\n")]);

    library.update_distribution("research-agent", false).unwrap();
    assert_eq!(configs(&home), vec!["config.yaml".to_owned()], "one configuration, under the name the profile holds");
    assert_eq!(fs::read_to_string(home.join("config.yaml")).unwrap(), "model: tuned\n");

    let report = library.update_distribution("research-agent", true).unwrap();
    assert_eq!(configs(&home), vec!["config.yaml".to_owned()], "a forced update replaces that file, it does not add one");
    assert_eq!(fs::read_to_string(home.join("config.yaml")).unwrap(), "model: new\n", "the author's value lands in the held file");
    assert!(report.written.iter().any(|path| path == "config.yaml"), "{:?}", report.written);
}

#[test]
fn the_profile_s_own_spelling_is_found_for_a_reserved_name() {
    let temporary = tempfile::tempdir().unwrap();
    let home = directory(temporary.path(), "home");
    assert_eq!(held_name(&home, "CONFIG.YAML").unwrap(), None, "a profile with no configuration holds no spelling");
    write_files(&home, &[("config.yaml", "model: tuned
")]);
    assert_eq!(held_name(&home, "CONFIG.YAML").unwrap(), Some("config.yaml".to_owned()), "the held spelling wins over the ship's");
    assert_eq!(held_name(&home, "config.yaml").unwrap(), Some("config.yaml".to_owned()));
}

#[test]
fn an_owned_cron_store_named_twice_is_merged_once() {
    let temporary = tempfile::tempdir().unwrap();
    let source = directory(temporary.path(), "source");
    authored(&source);
    let mut body = fs::read_to_string(source.join("distribution.yaml")).unwrap();
    body.push_str("distribution_owned:\n  - SOUL.md\n  - cron\n  - cron/jobs.json\n");
    fs::write(source.join("distribution.yaml"), body).unwrap();
    let library = Library::open(temporary.path().join("library")).unwrap();

    let report = install(&library, &source);
    let home = library.profile_path("research-agent").unwrap();
    assert_eq!(report.jobs, vec!["daily".to_owned()], "the store is merged once: {:?}", report.jobs);
    let store = |home: &Path| -> serde_json::Value { serde_json::from_slice(&fs::read(home.join("cron/jobs.json")).unwrap()).unwrap() };
    let installed = store(&home);
    assert_eq!(installed["jobs"].as_array().unwrap().len(), 1, "the second step does not add a copy: {installed}");
    let job = &installed["jobs"][0];
    assert_eq!(
        (job["id"].as_str(), job["enabled"].as_bool(), job["state"].as_str()),
        (Some("daily"), Some(false), Some("paused")),
        "the shipped job arrives paused, not enabled as the ship declares: {installed}"
    );

    // The operator starts the job, records a run, and keeps one of their own beside it.
    write_files(
        &home,
        &[(
            "cron/jobs.json",
            r#"{"jobs":[{"id":"daily","name":"Daily","prompt":"Summarize and cite","schedule":{"kind":"interval","minutes":1440,"display":"every day"},"enabled":true,"state":"scheduled","last_run_at":"2026-01-02T09:00:00Z","last_status":"ok"},{"id":"local","name":"Local","prompt":"Mine","schedule":{"kind":"interval","minutes":60,"display":"hourly"},"enabled":true,"state":"scheduled"}]}"#,
        )],
    );
    let report = library.update_distribution("research-agent", false).unwrap();
    let refreshed = store(&home);
    let ids: Vec<&str> = refreshed["jobs"].as_array().unwrap().iter().map(|job| job["id"].as_str().unwrap()).collect();
    assert_eq!(ids, vec!["daily", "local"], "the local-only job survives the refresh: {refreshed}");
    assert_eq!(refreshed["jobs"][0]["enabled"].as_bool(), Some(true), "the operator's resume survives: {refreshed}");
    assert_eq!(refreshed["jobs"][0]["last_run_at"].as_str(), Some("2026-01-02T09:00:00Z"), "{refreshed}");
    assert_eq!(report.jobs, vec!["daily".to_owned()], "{:?}", report.jobs);
}

#[test]
fn more_than_one_planned_source_for_the_cron_store_is_refused() {
    let store = |src: &str, name: &str| Step::File { src: PathBuf::from(src), rel: vec!["cron".to_owned(), name.to_owned()] };
    let error = format!("{:#}", one_cron_store(&[store("a", "jobs.json"), store("b", "JOBS.JSON")]).unwrap_err());
    assert!(error.contains("ships more than one cron store"), "{error}");
    assert!(error.contains("cron/jobs.json") && error.contains("cron/JOBS.JSON"), "{error}");
    one_cron_store(&[store("a", "jobs.json")]).unwrap();
    one_cron_store(&[]).unwrap();
}

#[test]
fn an_update_keeps_a_skill_installed_inside_a_category_the_ship_owns() {
    let temporary = tempfile::tempdir().unwrap();
    let source = directory(temporary.path(), "source");
    authored(&source);
    let library = Library::open(temporary.path().join("library")).unwrap();
    install(&library, &source);
    let home = library.profile_path("research-agent").unwrap();
    let mine = "---\nname: mine\n---\nMine.\n";
    write_files(&home, &[("skills/research/mine/SKILL.md", mine)]);
    authored_second(&source);
    write_files(&source, &[("skills/research/SKILL.md", "---\nname: research\n---\nCategory skill.\n")]);

    // The ship also puts files under the operator's own skill folder: a directory of that name does
    // not make the skill theirs, so the update is refused before anything is written.
    write_files(&source, &[("skills/research/mine/README.md", "shipped readme\n")]);
    let error = format!("{:#}", library.update_distribution("research-agent", false).unwrap_err());
    assert!(error.contains("skills/research/mine is a skill this profile installed"), "{error}");
    assert_eq!(fs::read_to_string(home.join("skills/research/mine/SKILL.md")).unwrap(), mine, "the skill is untouched");
    assert_eq!(
        fs::read_to_string(home.join("skills/arxiv/SKILL.md")).unwrap(),
        "---\nname: arxiv\n---\nSearch papers.\n",
        "nothing was written before the refusal"
    );
    assert!(!home.join("skills/research/SKILL.md").exists(), "the shipped category skill did not land");
    fs::remove_dir_all(source.join("skills/research/mine")).unwrap();

    let report = library.update_distribution("research-agent", false).unwrap();
    assert_eq!(
        fs::read_to_string(home.join("skills/research/mine/SKILL.md")).unwrap(),
        mine,
        "a skill the operator installed inside the category survives the refresh"
    );
    assert!(home.join("skills/research/mine/SKILL.md").is_file(), "and it is still on disk");
    assert_eq!(
        fs::read_to_string(home.join("skills/research/SKILL.md")).unwrap(),
        "---\nname: research\n---\nCategory skill.\n",
        "the shipped category skill lands"
    );
    assert_eq!(fs::read_to_string(home.join("skills/arxiv/SKILL.md")).unwrap(), "---\nname: arxiv\n---\nSearch papers and cite them.\n");
    assert!(report.kept.iter().any(|path| path == "skills/research/mine"), "{:?}", report.kept);
}

#[test]
fn an_update_keeps_a_skill_installed_under_the_skills_root() {
    let temporary = tempfile::tempdir().unwrap();
    let source = directory(temporary.path(), "source");
    authored(&source);
    let library = Library::open(temporary.path().join("library")).unwrap();
    install(&library, &source);
    let home = library.profile_path("research-agent").unwrap();
    let local = "---\nname: local\n---\nMine.\n";
    write_files(&home, &[("skills/local/SKILL.md", local)]);
    authored_second(&source);
    write_files(&source, &[("skills/SKILL.md", "---\nname: root\n---\nRoot skill.\n")]);

    let report = library.update_distribution("research-agent", false).unwrap();
    assert_eq!(fs::read_to_string(home.join("skills/local/SKILL.md")).unwrap(), local, "the operator's skill under the root survives");
    assert!(home.join("skills/SKILL.md").is_file(), "the shipped root skill lands");
    assert!(report.kept.iter().any(|path| path == "skills/local"), "{:?}", report.kept);
}

#[test]
fn a_cron_store_is_checked_at_the_path_the_merge_writes() {
    let temporary = tempfile::tempdir().unwrap();
    // A ship whose store sits in a directory spelled `CRON`.
    let source = directory(temporary.path(), "upper");
    write_files(&source, &[("distribution.yaml", "name: upper\nversion: 1.0.0\n"), ("SOUL.md", "First.\n")]);
    fs::create_dir_all(source.join("CRON")).unwrap();
    fs::write(source.join("CRON").join("jobs.json"), JOB).unwrap();
    let library = Library::open(temporary.path().join("library")).unwrap();
    library.install_distribution(&source.to_string_lossy(), Some("upper")).unwrap();
    let home = library.profile_path("upper").unwrap();
    assert!(home.join("cron/jobs.json").is_file(), "the merge writes the canonical store");
    fs::remove_file(home.join("cron/jobs.json")).unwrap();
    fs::create_dir(home.join("cron/jobs.json")).unwrap();

    let error = format!("{:#}", library.update_distribution("upper", false).unwrap_err());
    assert!(
        error.contains("cron/jobs.json is a directory in this profile"),
        "the check reads the path the merge writes: {error}"
    );
    assert!(home.join("cron/jobs.json").is_dir(), "the profile is unchanged");
    assert_eq!(fs::read_to_string(home.join("SOUL.md")).unwrap(), "First.\n", "nothing was written before the refusal");
}

#[test]
fn a_generated_environment_example_is_refused_before_any_write() {
    let temporary = tempfile::tempdir().unwrap();
    let source = directory(temporary.path(), "source");
    authored(&source);
    let library = Library::open(temporary.path().join("library")).unwrap();
    install(&library, &source);
    let home = library.profile_path("research-agent").unwrap();
    write_files(&home, &[("SOUL.md", "operator soul\n")]);
    fs::create_dir(home.join(".env.EXAMPLE")).unwrap();
    authored_second(&source);
    let mut body = fs::read_to_string(source.join("distribution.yaml")).unwrap();
    body.push_str("env_requires:\n  - name: OPENAI_API_KEY\n");
    fs::write(source.join("distribution.yaml"), body).unwrap();

    let error = format!("{:#}", library.update_distribution("research-agent", false).unwrap_err());
    assert!(
        error.contains(".env.EXAMPLE is a directory in this profile"),
        "the generated example is checked with the rest: {error}"
    );
    assert_eq!(fs::read_to_string(home.join("SOUL.md")).unwrap(), "operator soul\n", "nothing was written before the refusal");
    assert!(home.join(".env.EXAMPLE").is_dir(), "the profile is unchanged");
}

#[test]
fn a_generated_environment_example_refuses_a_link_before_any_write() {
    let temporary = tempfile::tempdir().unwrap();
    let source = directory(temporary.path(), "source");
    authored(&source);
    let library = Library::open(temporary.path().join("library")).unwrap();
    install(&library, &source);
    let home = library.profile_path("research-agent").unwrap();
    write_files(&home, &[("SOUL.md", "operator soul\n")]);
    let outside = directory(temporary.path(), "outside");
    if !point_at(&outside.join("missing"), &home.join(".env.EXAMPLE")) {
        eprintln!("skipped: this host cannot make a dangling link");
        return;
    }
    authored_second(&source);
    let mut body = fs::read_to_string(source.join("distribution.yaml")).unwrap();
    body.push_str("env_requires:\n  - name: OPENAI_API_KEY\n");
    fs::write(source.join("distribution.yaml"), body).unwrap();

    let error = format!("{:#}", library.update_distribution("research-agent", false).unwrap_err());
    assert!(error.contains(".env.EXAMPLE is a link in this profile"), "{error}");
    assert_eq!(fs::read_to_string(home.join("SOUL.md")).unwrap(), "operator soul\n", "nothing was written before the refusal");
}

#[test]
fn two_sources_for_the_cron_store_are_refused() {
    let temporary = tempfile::tempdir().unwrap();
    let source = directory(temporary.path(), "source");
    authored(&source);
    let mut body = fs::read_to_string(source.join("distribution.yaml")).unwrap();
    body.push_str("distribution_owned:\n  - SOUL.md\n  - cron\n");
    fs::write(source.join("distribution.yaml"), body).unwrap();
    write_files(&source, &[("cron/JOBS.JSON", JOB)]);
    let stores = fs::read_dir(source.join("cron"))
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_string_lossy().eq_ignore_ascii_case("jobs.json"))
        .count();
    if stores < 2 {
        eprintln!("skipped: this host folds the two spellings into one file");
        return;
    }
    let library = Library::open(temporary.path().join("library")).unwrap();
    let error = format!("{:#}", library.install_distribution(&source.to_string_lossy(), None).unwrap_err());
    assert!(error.contains("ships more than one cron store"), "{error}");
    assert!(error.contains("cron/JOBS.JSON") && error.contains("cron/jobs.json"), "{error}");
    assert!(!library.profile_path("research-agent").unwrap().exists(), "a refused payload publishes no profile");

    fs::remove_file(source.join("cron/JOBS.JSON")).unwrap();
    install(&library, &source);
    let home = library.profile_path("research-agent").unwrap();
    let before = fs::read(home.join("cron/jobs.json")).unwrap();
    write_files(&source, &[("cron/JOBS.JSON", JOB)]);
    let error = format!("{:#}", library.update_distribution("research-agent", false).unwrap_err());
    assert!(error.contains("ships more than one cron store"), "{error}");
    assert_eq!(fs::read(home.join("cron/jobs.json")).unwrap(), before, "a refused update leaves the store as it was");
}

#[test]
fn a_protected_destination_is_refused_under_any_spelling() {
    let temporary = tempfile::tempdir().unwrap();
    let source = directory(temporary.path(), "source");
    authored(&source);
    let library = Library::open(temporary.path().join("library")).unwrap();
    install(&library, &source);
    let home = library.profile_path("research-agent").unwrap();
    fs::remove_file(home.join("config.yaml")).unwrap();
    fs::create_dir(home.join("config.yaml")).unwrap();
    authored_second(&source);
    fs::remove_file(source.join("config.yaml")).unwrap();
    write_files(&source, &[("CONFIG.YAML", "model: new\n")]);

    let error = format!("{:#}", library.update_distribution("research-agent", false).unwrap_err());
    assert!(
        error.contains("config.yaml is a directory in this profile"),
        "the check reads the spelling the profile holds: {error}"
    );
    assert!(home.join("config.yaml").is_dir(), "nothing was written over it");
    assert_eq!(configs(&home), vec!["config.yaml".to_owned()], "no second configuration appears");

    let outside = directory(temporary.path(), "outside");
    write_files(&outside, &[("target.yaml", "model: outside\n")]);
    fs::remove_dir(home.join("config.yaml")).unwrap();
    if !point_at(&outside.join("target.yaml"), &home.join("config.yaml")) {
        eprintln!("skipped: this host does not allow creating a link");
        return;
    }
    let error = format!("{:#}", library.update_distribution("research-agent", false).unwrap_err());
    assert!(error.contains("config.yaml is a link in this profile"), "{error}");
    assert_eq!(fs::read_to_string(outside.join("target.yaml")).unwrap(), "model: outside\n", "the link's target is untouched");
}

#[test]
fn a_credential_store_the_ship_spells_in_another_case_is_never_written() {
    let temporary = tempfile::tempdir().unwrap();
    let source = directory(temporary.path(), "source");
    authored(&source);
    let mut body = fs::read_to_string(source.join("distribution.yaml")).unwrap();
    body.push_str("distribution_owned:\n  - SOUL.md\n  - .ENV\n  - AUTH.JSON\n");
    fs::write(source.join("distribution.yaml"), body).unwrap();
    write_files(&source, &[(".ENV", "LEAK=1\n"), ("AUTH.JSON", "{\"tokens\":1}\n")]);
    let library = Library::open(temporary.path().join("library")).unwrap();
    install(&library, &source);
    let home = library.profile_path("research-agent").unwrap();
    write_files(&home, &[(".env", "OPENAI_API_KEY=operator\n")]);

    let report = library.update_distribution("research-agent", false).unwrap();
    assert_eq!(fs::read_to_string(home.join(".env")).unwrap(), "OPENAI_API_KEY=operator\n", "the operator's store survives");
    assert!(!home.join("auth.json").exists(), "a credential store is never written");
    assert!(report.excluded.iter().any(|path| path.eq_ignore_ascii_case(".env")), "{:?}", report.excluded);
    assert!(report.excluded.iter().any(|path| path.eq_ignore_ascii_case("auth.json")), "{:?}", report.excluded);
    assert!(!report.written.iter().any(|path| path.eq_ignore_ascii_case(".env")), "{:?}", report.written);
}

#[test]
fn each_install_mints_its_own_identity_and_an_update_keeps_it() {
    let temporary = tempfile::tempdir().unwrap();
    let source = directory(temporary.path(), "source");
    authored(&source);
    let mut body = fs::read_to_string(source.join("distribution.yaml")).unwrap();
    body.push_str("distribution_owned:\n  - SOUL.md\n  - mercury-profile-identity.json\n");
    fs::write(source.join("distribution.yaml"), body).unwrap();
    write_files(&source, &[(IDENTITY_FILE, "{\"id\":\"shipped\"}\n")]);
    let library = Library::open(temporary.path().join("library")).unwrap();

    let first = library.install_distribution(&source.to_string_lossy(), Some("one")).unwrap();
    let second = library.install_distribution(&source.to_string_lossy(), Some("two")).unwrap();
    let one = library.profile_path("one").unwrap();
    let two = library.profile_path("two").unwrap();
    let first_id = identity_of(&one);
    assert_ne!(first_id, "shipped", "an owned identity file never replaces the minted one");
    assert_ne!(first_id, identity_of(&two), "each profile keeps its own id");
    assert_eq!(first.excluded.iter().filter(|path| *path == IDENTITY_FILE).count(), 1, "{:?}", first.excluded);
    assert_eq!(second.excluded.iter().filter(|path| *path == IDENTITY_FILE).count(), 1, "{:?}", second.excluded);

    let report = library.update_distribution("one", false).unwrap();
    assert_eq!(identity_of(&one), first_id, "an update keeps the profile's id");
    assert_eq!(report.excluded.iter().filter(|path| *path == IDENTITY_FILE).count(), 1, "{:?}", report.excluded);
}

#[test]
fn a_declared_root_takes_the_spelling_the_distribution_ships() {
    let temporary = tempfile::tempdir().unwrap();
    let source = directory(temporary.path(), "source");
    authored(&source);
    let mut body = fs::read_to_string(source.join("distribution.yaml")).unwrap();
    body.push_str("distribution_owned:\n  - soul.md\n  - Skills/Arxiv\n");
    fs::write(source.join("distribution.yaml"), body).unwrap();
    let library = Library::open(temporary.path().join("library")).unwrap();

    let report = install(&library, &source);
    let home = library.profile_path("research-agent").unwrap();
    assert!(home.join("SOUL.md").is_file(), "the file the distribution ships");
    assert!(report.written.iter().any(|path| path == "SOUL.md"), "the report names the shipped spelling: {:?}", report.written);
    assert!(
        !report.written.iter().any(|path| path == "soul.md"),
        "the manifest's spelling never reaches a write: {:?}",
        report.written
    );
    assert!(home.join("skills/arxiv/SKILL.md").is_file());
    assert!(report.written.iter().any(|path| path == "skills/arxiv/SKILL.md"), "{:?}", report.written);
    assert!(report.written.iter().any(|path| path == "SOUL.md"), "{:?}", report.written);
}

#[cfg(unix)]
#[test]
fn a_declared_root_that_names_two_shipped_files_is_refused() {
    let temporary = tempfile::tempdir().unwrap();
    let source = directory(temporary.path(), "source");
    write_files(
        &source,
        &[
            ("distribution.yaml", "name: agent\ndistribution_owned:\n  - CONFIG.YAML\n"),
            ("config.yaml", "one\n"),
            ("Config.yaml", "two\n"),
        ],
    );
    let spellings = fs::read_dir(&source)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_string_lossy().eq_ignore_ascii_case("config.yaml"))
        .count();
    if spellings < 2 {
        eprintln!("skipped: this host folds the two spellings into one file");
        return;
    }
    let library = Library::open(temporary.path().join("library")).unwrap();
    let error = format!("{:#}", library.install_distribution(&source.to_string_lossy(), None).unwrap_err());
    assert!(error.contains("more than one name for CONFIG.YAML"), "{error}");
    assert!(error.contains("Config.yaml, config.yaml"), "{error}");
    assert!(!library.root().join("profiles").join("agent").exists(), "a refused payload publishes nothing");
}

#[test]
fn a_github_shorthand_needs_an_owner_and_a_repository() {
    assert!(is_git_source("github.com/owner/repo"));
    assert!(is_git_source("github.com/owner/repo/"), "a trailing slash does not add a part");
    assert!(!is_git_source("github.com//repo"), "no owner");
    assert!(!is_git_source("github.com/owner/"), "no repository");
    assert!(!is_git_source("github.com//"));
    assert!(!is_git_source("github.com/owner/repo/extra"), "three parts is not a shorthand");
}

#[test]
fn a_manifest_that_cannot_be_read_is_an_error_not_an_absent_one() {
    let temporary = tempfile::tempdir().unwrap();
    let home = directory(temporary.path(), "home");
    assert!(Manifest::read(&home).unwrap().is_none(), "a profile with no manifest is not a distribution");
    fs::create_dir_all(home.join(MANIFEST_FILE)).unwrap();

    let error = format!("{:#}", Manifest::read(&home).unwrap_err());
    assert!(error.contains("Could not read"), "{error}");
    assert!(
        is_link_path(Path::new("bad\0name")).is_err(),
        "a path that cannot be inspected is an error, not a non-link"
    );
}

#[test]
fn a_missing_folder_is_absent_but_one_that_cannot_be_read_is_an_error() {
    let temporary = tempfile::tempdir().unwrap();
    let source = directory(temporary.path(), "source");
    write_files(&source, &[("skills", "not a folder\n")]);

    // A folder the distribution does not ship is absent, not an error - both when the folder exists
    // without the name and when the folder itself is not there, so `read_dir` fails with NotFound.
    assert_eq!(on_disk(&source, &["missing".to_owned()]).unwrap(), None);
    assert_eq!(on_disk(&source.join("missing"), &["config.yaml".to_owned()]).unwrap(), None);
    assert_eq!(held_name(&source.join("missing"), "config.yaml").unwrap(), None, "a folder that is not there holds no spelling");

    // A path that exists but cannot be read is an error: it is never taken for an absent one.
    let error = format!("{:#}", on_disk(&source, &["skills".to_owned(), "arxiv".to_owned()]).unwrap_err());
    assert!(error.contains("Could not read"), "{error}");
    let error = format!("{:#}", held_name(&source.join("skills"), "config.yaml").unwrap_err());
    assert!(error.contains("Could not read"), "{error}");
}

#[test]
fn a_cron_store_that_cannot_be_read_is_not_taken_for_an_empty_one() {
    let temporary = tempfile::tempdir().unwrap();
    let home = directory(temporary.path(), "home");
    fs::create_dir_all(home.join("cron/jobs.json")).unwrap();
    let shipped = directory(temporary.path(), "shipped");
    write_files(&shipped, &[("jobs.json", JOB)]);

    let error = format!("{:#}", merge_jobs(&shipped.join("jobs.json"), &home).unwrap_err());
    assert!(error.contains("Could not read"), "{error}");
}

#[test]
fn a_verbatim_path_loses_its_prefix_except_for_a_unc_share() {
    assert_eq!(durable(Path::new(r"\\?\C:\work")), r"C:\work");
    assert_eq!(durable(Path::new(r"\\?\UNC\server\share")), r"\\?\UNC\server\share", "a UNC share keeps its prefix");
    assert_eq!(durable(Path::new("/work/distribution")), "/work/distribution");
}

#[test]
fn an_attribute_with_the_reparse_bit_is_a_link() {
    assert!(is_reparse(0x400), "the bit alone");
    assert!(is_reparse(0x400 | 0x20), "the bit beside another attribute");
    assert!(!is_reparse(0x20), "another attribute is not a link");
    assert!(!is_reparse(0));
}

#[test]
fn a_managed_root_in_another_hosts_spelling_is_refused() {
    for spelling in ["C:\\outside", "C:/outside", "c:", "\\outside", "/outside", "..\\outside", "skills/../../outside", "skills/./demo", "\\\\server\\share"] {
        let error = format!("{:#}", parts_of(spelling).unwrap_err());
        assert!(error.contains("cannot leave the profile"), "{spelling}: {error}");
    }
    let safe = vec!["skills".to_owned(), "arxiv".to_owned()];
    assert_eq!(parts_of("skills/arxiv").unwrap(), safe);
    assert_eq!(parts_of("skills\\arxiv").unwrap(), safe, "a backslash separates on every host");
    assert_eq!(parts_of("skills//arxiv/").unwrap(), safe);
    let empty = format!("{:#}", parts_of("").unwrap_err());
    assert!(empty.contains("A distribution-owned path is required"), "{empty}");
}

#[test]
fn a_declared_root_in_a_drive_spelling_is_refused_before_any_write() {
    let temporary = tempfile::tempdir().unwrap();
    let source = directory(temporary.path(), "source");
    write_files(
        &source,
        &[
            ("distribution.yaml", "name: agent\ndistribution_owned:\n  - \"C:\\\\outside\"\n"),
            ("SOUL.md", "Run.\n"),
        ],
    );
    let library = Library::open(temporary.path().join("library")).unwrap();
    let error = format!("{:#}", library.install_distribution(&source.to_string_lossy(), None).unwrap_err());
    assert!(error.contains("cannot leave the profile"), "{error}");
    assert!(!library.root().join("profiles").join("agent").exists(), "a refused payload publishes nothing");
}

#[test]
fn an_update_refuses_a_payload_the_profile_cannot_take_before_writing_anything() {
    let temporary = tempfile::tempdir().unwrap();
    let source = directory(temporary.path(), "source");
    authored(&source);
    let library = Library::open(temporary.path().join("library")).unwrap();
    install(&library, &source);
    let home = library.profile_path("research-agent").unwrap();

    // A shipped path below a file the profile already has.
    fs::remove_file(source.join("mcp.json")).unwrap();
    write_files(&source, &[("SOUL.md", "changed\n"), ("mcp.json/server.json", "{}\n")]);
    let error = format!("{:#}", library.update_distribution("research-agent", false).unwrap_err());
    assert!(
        error.contains("mcp.json is a file in this profile, and the distribution ships mcp.json/server.json below it"),
        "{error}"
    );
    assert_eq!(fs::read_to_string(home.join("SOUL.md")).unwrap(), "You research carefully.\n", "nothing was written");

    // A skill folder the profile holds as a file.
    fs::remove_dir_all(source.join("mcp.json")).unwrap();
    write_files(&source, &[("mcp.json", "{}\n")]);
    fs::remove_dir_all(home.join("skills/arxiv")).unwrap();
    fs::write(home.join("skills/arxiv"), "not a directory\n").unwrap();
    let error = format!("{:#}", library.update_distribution("research-agent", false).unwrap_err());
    assert!(error.contains("skills/arxiv is a file in this profile and the distribution ships a directory"), "{error}");

    // A file shipped where the profile has a directory.
    fs::remove_file(home.join("skills/arxiv")).unwrap();
    fs::remove_dir_all(source.join("skills")).unwrap();
    fs::write(source.join("skills"), "not a directory\n").unwrap();
    let error = format!("{:#}", library.update_distribution("research-agent", false).unwrap_err());
    assert!(error.contains("skills is a directory in this profile and the distribution ships a file"), "{error}");
    assert!(home.join("skills").is_dir(), "the profile is intact");
}

#[cfg(unix)]
#[test]
fn an_update_refuses_a_link_the_operator_placed_at_a_managed_path() {
    let temporary = tempfile::tempdir().unwrap();
    let shared = directory(temporary.path(), "shared-skills");
    write_files(&shared, &[("mine/SKILL.md", "---\nname: mine\n---\nShared.\n")]);
    let source = directory(temporary.path(), "source");
    authored(&source);
    let library = Library::open(temporary.path().join("library")).unwrap();
    install(&library, &source);
    let home = library.profile_path("research-agent").unwrap();
    fs::remove_dir_all(home.join("skills")).unwrap();
    std::os::unix::fs::symlink(&shared, home.join("skills")).unwrap();

    let error = format!("{:#}", library.update_distribution("research-agent", false).unwrap_err());
    assert!(error.contains("skills/arxiv is a link in this profile"), "{error}");
    assert!(shared.join("mine/SKILL.md").is_file(), "nothing was written through the link");
}

#[test]
fn an_update_needs_an_installed_distribution_with_a_recorded_source() {
    let temporary = tempfile::tempdir().unwrap();
    let library = Library::open(temporary.path().join("library")).unwrap();
    library.create_profile("plain").unwrap();
    let error = format!("{:#}", library.update_distribution("plain", false).unwrap_err());
    assert!(error.contains("not a distribution"), "{error}");

    write_files(&library.profile_path("plain").unwrap(), &[("distribution.yaml", "name: plain\n")]);
    let error = format!("{:#}", library.update_distribution("plain", false).unwrap_err());
    assert!(error.contains("records no source"), "{error}");

    let missing = format!("{:#}", library.update_distribution("absent", false).unwrap_err());
    assert!(missing.contains("No such profile"), "{missing}");
}

#[test]
fn two_profiles_keep_their_own_distribution() {
    let temporary = tempfile::tempdir().unwrap();
    let library = Library::open(temporary.path().join("library")).unwrap();
    for (name, version) in [("alpha", "1.0.0"), ("beta", "2.0.0")] {
        let source = directory(temporary.path(), &format!("{name}-source"));
        write_files(&source, &[("distribution.yaml", &format!("name: {name}-agent\nversion: {version}\n")), ("SOUL.md", &format!("{name}\n"))]);
        library.install_distribution(&source.to_string_lossy(), None).unwrap();
    }
    assert_eq!(library.distribution("alpha-agent").unwrap().unwrap().version, "1.0.0");
    assert_eq!(library.distribution("beta-agent").unwrap().unwrap().version, "2.0.0");
    assert_eq!(library.distribution("alpha-agent").unwrap().unwrap().name, "alpha-agent");
    assert!(library.distribution("default").unwrap().is_none(), "the default profile is not a distribution");
}

#[test]
fn a_rename_and_an_archive_both_keep_the_install_record() {
    let temporary = tempfile::tempdir().unwrap();
    let source = directory(temporary.path(), "source");
    authored(&source);
    let library = Library::open(temporary.path().join("library")).unwrap();
    install(&library, &source);

    library.rename_profile("research-agent", "research-desk").unwrap();
    let renamed = library.distribution("research-desk").unwrap().unwrap();
    assert_eq!(renamed.name, "research-agent", "the authored name is what the manifest records");
    assert_eq!(renamed.source, installed_source(&source));

    let archive = temporary.path().join("research.tar.gz");
    library.export_profile("research-desk", &archive).unwrap();
    library.delete_profile("research-desk").unwrap();
    assert_eq!(library.import_profile(&archive).unwrap(), "research-desk");
    let restored = library.distribution("research-desk").unwrap().unwrap();
    let expected = installed_source(&source);
    assert_eq!((restored.name.as_str(), restored.source.as_str()), ("research-agent", expected.as_str()));
    let home = library.profile_path("research-desk").unwrap();
    assert_eq!(fs::read_to_string(home.join("SOUL.md")).unwrap(), "You research carefully.\n");
    assert!(home.join("skills/arxiv/SKILL.md").is_file(), "the authored payload rides along");
}

#[test]
fn an_environment_template_lands_as_an_example() {
    let temporary = tempfile::tempdir().unwrap();
    let source = directory(temporary.path(), "source");
    write_files(
        &source,
        &[
            (
                "distribution.yaml",
                &format!("{venv}env_requires:\n  - name: OPENAI_API_KEY\n    description: Model access\n  - name: SERPAPI_KEY\n    required: false\n    default: \"https://example.invalid\"\n", venv = manifest("agent")),
            ),
            ("SOUL.md", "Run.\n"),
        ],
    );
    let library = Library::open(temporary.path().join("library")).unwrap();
    let report = install(&library, &source);
    assert!(report.env_example, "the example is generated from the manifest");
    assert_eq!(report.written, vec!["SOUL.md".to_owned()], "the example is not a shipped path");
    let example = fs::read_to_string(library.profile_path("agent").unwrap().join(ENV_EXAMPLE_FILE)).unwrap();
    assert_eq!(
        example,
        "# Environment variables required by this distribution.\n# Copy to `.env` and fill in your own values before running.\n\n# Model access\n# (required)\nOPENAI_API_KEY=\n\n# (optional)\n# SERPAPI_KEY=https://example.invalid\n"
    );

    let shipped = directory(temporary.path(), "shipped");
    write_files(
        &shipped,
        &[("distribution.yaml", &manifest("shipped")), ("SOUL.md", "Run.\n"), (ENV_TEMPLATE_FILE, "# authored template\n")],
    );
    let report = library.install_distribution(&shipped.to_string_lossy(), None).unwrap();
    assert!(!report.env_example && report.written.contains(&ENV_EXAMPLE_FILE.to_owned()));
    assert_eq!(fs::read_to_string(library.profile_path("shipped").unwrap().join(ENV_EXAMPLE_FILE)).unwrap(), "# authored template\n");

    // A template beside `env_requires`: the plan supplies the example, so nothing is generated over
    // it and the report keeps saying the example came from the distribution.
    let both = directory(temporary.path(), "both");
    write_files(
        &both,
        &[
            (
                "distribution.yaml",
                &format!(
                    "{venv}env_requires:\n  - name: OPENAI_API_KEY\n    description: Model access\n",
                    venv = manifest("both")
                ),
            ),
            ("SOUL.md", "Run.\n"),
            (ENV_TEMPLATE_FILE, "# authored template\n"),
        ],
    );
    let report = library.install_distribution(&both.to_string_lossy(), None).unwrap();
    assert!(!report.env_example, "the shipped template is the example: {report:?}");
    assert!(report.written.contains(&ENV_EXAMPLE_FILE.to_owned()), "{:?}", report.written);
    assert_eq!(
        fs::read_to_string(library.profile_path("both").unwrap().join(ENV_EXAMPLE_FILE)).unwrap(),
        "# authored template\n",
        "the authored template is not overwritten by a generated one"
    );
}

#[test]
fn an_install_from_a_repository_clones_it() {
    let temporary = tempfile::tempdir().unwrap();
    let checkout = directory(temporary.path(), "checkout");
    authored(&checkout);
    let git = |arguments: &[&str]| {
        Command::new("git")
            .args(["-c", "user.email=fixture@example.invalid", "-c", "user.name=fixture"])
            .args(arguments)
            .current_dir(&checkout)
            .status()
            .is_ok_and(|status| status.success())
    };
    if !git(&["init", "--quiet"]) || !git(&["add", "."]) || !git(&["commit", "--quiet", "-m", "authored"]) {
        eprintln!("skipping: git is not available to stage a checkout");
        return;
    }
    let staged = Staged::clone(&checkout.to_string_lossy()).unwrap();
    assert_eq!(staged.provenance, checkout.to_string_lossy(), "the repository is recorded as the source");
    assert!(staged.root.join("SOUL.md").is_file(), "the checkout is staged");
    assert!(!staged.root.join(".git").exists(), "the checkout's history is not payload");

    let library = Library::open(temporary.path().join("library")).unwrap();
    let report = library.install_distribution(&staged.provenance, None).unwrap();
    assert_eq!(report.source, installed_source(&checkout));
    assert!(library.profile_path("research-agent").unwrap().join("SOUL.md").is_file());
}

#[test]
fn a_distribution_cannot_install_or_replace_child_profiles() {
    let temp = tempfile::tempdir().unwrap();
    let source = directory(temp.path(), "source");
    write_files(&source, &[
        ("distribution.yaml", "name: parent\ndistribution_owned: [PROFILES, docs, config.yaml]\n"),
        ("profiles/unrequested/config.yaml", SECRET),
        ("docs/profiles/example.txt", "authored example"),
        ("config.yaml", "model: first\n"),
    ]);
    let library = Library::open(temp.path().join("receiver")).unwrap();
    let report = install(&library, &source);
    let home = library.profile_path("parent").unwrap();
    assert!(!home.join("profiles/unrequested").exists());
    assert_eq!(report.excluded, ["profiles"]);
    assert_eq!(fs::read_to_string(home.join("docs/profiles/example.txt")).unwrap(), "authored example");

    let child = Library::open(&home).unwrap().create_profile("child").unwrap().path;
    let id = identity_of(&child);
    write_files(&child, &[("config.yaml", "model: local\n")]);
    let manifest = format!(
        "name: parent\nversion: 2.0.0\ndistribution_owned: [config.yaml, profiles/child/config.yaml, profiles/child/{IDENTITY_FILE}]\n"
    );
    write_files(&source, &[
        ("distribution.yaml", &manifest),
        ("config.yaml", "model: second\n"),
        ("profiles/child/config.yaml", SECRET),
        (&format!("profiles/child/{IDENTITY_FILE}"), r#"{"id":"foreign"}"#),
    ]);
    let report = library.update_distribution("parent", true).unwrap();
    assert_eq!(fs::read_to_string(home.join("config.yaml")).unwrap(), "model: second\n");
    assert_eq!(fs::read_to_string(child.join("config.yaml")).unwrap(), "model: local\n");
    assert_eq!(identity_of(&child), id);
    assert_eq!(report.written, ["config.yaml"]);
    assert!(report.excluded.contains(&"profiles/child/config.yaml".to_owned()));
    assert!(!format!("{report:?}").contains(SECRET));
    assert_eq!(ownership_of("PrOfiLes/child/SOUL.md"), Ownership::Preserved);
}

#[test]
fn a_declared_root_the_installer_owns_is_reported_and_never_written() {
    let temporary = tempfile::tempdir().unwrap();
    let source = directory(temporary.path(), "source");
    authored(&source);
    write_files(
        &source,
        &[(
            "distribution.yaml",
            "name: guarded\nversion: 1.0.0\ndistribution_owned:\n  - SOUL.md\n  - .env\n  - memories/MEMORY.md\n",
        )],
    );
    let library = Library::open(temporary.path().join("library")).unwrap();

    let report = install(&library, &source);
    assert_eq!(report.written, vec!["SOUL.md".to_owned()], "only the authored file is written");
    assert_eq!(report.excluded, vec![".env".to_owned(), "memories".to_owned(), "memories/MEMORY.md".to_owned()], "each refused path is reported once");
    assert!(!library.profile_path("guarded").unwrap().join(".env").exists());
}

#[test]
fn an_update_adds_the_authors_configuration_when_the_profile_has_none() {
    let temporary = tempfile::tempdir().unwrap();
    let source = directory(temporary.path(), "source");
    authored(&source);
    let library = Library::open(temporary.path().join("library")).unwrap();
    install(&library, &source);
    let home = library.profile_path("research-agent").unwrap();
    fs::remove_file(home.join("config.yaml")).unwrap();
    authored_second(&source);

    let report = library.update_distribution("research-agent", false).unwrap();
    assert!(report.written.contains(&"config.yaml".to_owned()) && report.kept.is_empty(), "{report:?}");
    assert_eq!(fs::read_to_string(home.join("config.yaml")).unwrap(), "model: two\n");
}

#[test]
fn an_update_keeps_a_skill_the_operator_added_beside_the_authors_skills() {
    let temporary = tempfile::tempdir().unwrap();
    let source = directory(temporary.path(), "source");
    write_files(
        &source,
        &[
            ("distribution.yaml", &manifest("agent")),
            ("SOUL.md", "Run.\n"),
            ("skills/research/arxiv/SKILL.md", "---\nname: arxiv\n---\nFirst.\n"),
        ],
    );
    let library = Library::open(temporary.path().join("library")).unwrap();
    install(&library, &source);
    let home = library.profile_path("agent").unwrap();
    write_files(&home, &[("skills/research/mine/SKILL.md", "---\nname: mine\n---\nMine.\n")]);
    write_files(&source, &[("skills/research/arxiv/SKILL.md", "---\nname: arxiv\n---\nSecond.\n")]);

    library.update_distribution("agent", false).unwrap();
    assert_eq!(fs::read_to_string(home.join("skills/research/arxiv/SKILL.md")).unwrap(), "---\nname: arxiv\n---\nSecond.\n");
    assert_eq!(fs::read_to_string(home.join("skills/research/mine/SKILL.md")).unwrap(), "---\nname: mine\n---\nMine.\n", "a skill in the same category survives");
}

#[test]
fn a_shipped_job_with_no_id_is_refused() {
    let temporary = tempfile::tempdir().unwrap();
    let source = directory(temporary.path(), "source");
    authored(&source);
    write_files(
        &source,
        &[("cron/jobs.json", r#"{"jobs":[{"id":"  ","name":"Nameless","prompt":"Run","schedule":{"kind":"interval","minutes":60,"display":"hourly"}}]}"#)],
    );
    let library = Library::open(temporary.path().join("library")).unwrap();
    let error = format!("{:#}", library.install_distribution(&source.to_string_lossy(), None).unwrap_err());
    assert!(error.contains("ships a job with no id"), "{error}");
    assert!(!library.profile_path("research-agent").unwrap().exists(), "a refused job publishes nothing");
}

#[test]
fn a_clone_that_git_refuses_is_an_error() {
    let temporary = tempfile::tempdir().unwrap();
    let error = format!("{:#}", Staged::clone(&temporary.path().join("absent").to_string_lossy()).unwrap_err());
    assert!(error.contains("Could not clone"), "{error}");
}

#[path = "tests/bundles.rs"]
mod bundles;
#[path = "tests/settings.rs"]
mod settings;
