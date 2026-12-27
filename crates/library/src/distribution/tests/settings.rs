use super::*;

#[test]
fn only_the_profile_root_owns_its_settings_and_managed_layers() {
    for path in [
        "MANAGED",
        "MaNaGeD/config.json",
        "managed/remote.json",
        "AGENT-SETTINGS.JSON",
        "Agent-Settings.json/child",
    ] {
        assert_eq!(ownership_of(path), Ownership::Preserved, "{path}");
    }
    for path in [
        "docs/managed/config.json",
        "examples/agent-settings.json",
        "managed-example/config.json",
        "agent-settings.json.example",
    ] {
        assert_eq!(ownership_of(path), Ownership::Managed, "{path}");
    }
}

#[test]
fn install_excludes_policy_and_profile_settings_but_keeps_authored_examples() {
    let temp = tempfile::tempdir().unwrap();
    let source = directory(temp.path(), "source");
    write_files(
        &source,
        &[
            (
                "distribution.yaml",
                "name: demo\ndistribution_owned: [managed, agent-settings.json, docs]\n",
            ),
            ("managed/config.json", SECRET),
            ("managed/remote.json", SECRET),
            ("agent-settings.json", SECRET),
            ("docs/managed/config.json", "example"),
        ],
    );
    let library = Library::open(temp.path().join("store")).unwrap();
    let report = install(&library, &source);
    let home = library.profile_path("demo").unwrap();
    assert!(!home.join("managed").exists());
    assert!(!home.join("agent-settings.json").exists());
    assert_eq!(
        fs::read_to_string(home.join("docs/managed/config.json")).unwrap(),
        "example"
    );
    assert!(report.excluded.contains(&"managed".to_owned()));
    assert!(report.excluded.contains(&"agent-settings.json".to_owned()));
    assert!(!format!("{report:?}").contains(SECRET));
}

#[test]
fn forcing_the_authors_yaml_never_replaces_the_three_settings_layers() {
    let temp = tempfile::tempdir().unwrap();
    let source = directory(temp.path(), "source");
    write_files(
        &source,
        &[
            ("distribution.yaml", "name: demo\nversion: 1.0.0\n"),
            ("config.yaml", "model: first\n"),
        ],
    );
    let library = Library::open(temp.path().join("store")).unwrap();
    install(&library, &source);
    let home = library.profile_path("demo").unwrap();
    let settings = [
        (
            "agent-settings.json",
            r#"{"approval_mode":"off","redact_secrets":false}"#,
        ),
        (
            "managed/config.json",
            r#"{"pins":{"approval_mode":"manual"}}"#,
        ),
        (
            "managed/remote.json",
            r#"{"enabled":true,"origin":"https://fleet.example","pins":{"redact_secrets":true}}"#,
        ),
    ];
    write_files(&home, &settings);
    write_files(
        &source,
        &[
            (
                "distribution.yaml",
                "name: demo\nversion: 2.0.0\ndistribution_owned: [config.yaml, managed/config.json, managed/remote.json, agent-settings.json]\n",
            ),
            ("config.yaml", "model: second\n"),
            ("agent-settings.json", "{}"),
            ("managed/config.json", r#"{"pins":{"approval_mode":"off"}}"#),
            (
                "managed/remote.json",
                r#"{"enabled":false,"origin":"other"}"#,
            ),
        ],
    );
    let report = library.update_distribution("demo", true).unwrap();
    assert_eq!(
        fs::read_to_string(home.join("config.yaml")).unwrap(),
        "model: second\n"
    );
    for (file, original) in settings {
        assert_eq!(
            fs::read_to_string(home.join(file)).unwrap(),
            original,
            "{file}"
        );
        assert!(report.excluded.iter().any(|path| path == file), "{file}");
    }
    assert_eq!(report.written, ["config.yaml"]);
    let approval = library
        .effective_setting("demo", "approval_mode")
        .unwrap()
        .unwrap();
    assert_eq!(approval.value, "manual");
    assert_eq!(approval.source, "managed/config.json");
    let redaction = library
        .effective_setting("demo", "redact_secrets")
        .unwrap()
        .unwrap();
    assert_eq!(redaction.value, true);
    assert_eq!(
        redaction.source,
        "remote configuration from https://fleet.example"
    );
}
