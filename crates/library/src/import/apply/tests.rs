use super::*;
use crate::import::preview::tests::profile;

fn library() -> (tempfile::TempDir, Library) {
    let directory = tempfile::tempdir().unwrap();
    let library = Library::open(directory.path().join("mercury")).unwrap();
    (directory, library)
}

fn origin(report: &ImportReport) -> String {
    match &report.session.source {
        SessionSource::Upstream { session_id, .. } => session_id.clone(),
        other => panic!("not an upstream import: {other:?}"),
    }
}

#[test]
fn messaging_import_retains_binding_references_without_activating_or_copying_values() {
    let source = tempfile::tempdir().unwrap();
    let root = source.path();
    fs::write(
        root.join("config.yaml"),
        r#"
gateway:
  platforms:
    feishu: {enabled: true, extra: {domain: private, home_channel: private}}
  weixin: {enabled: false, token: private, allowed_users: [private], dm_policy: pairing, group_policy: private}
  wecom_callback: {enabled: true}
platforms:
  qqbot: {app_id: private, group_allowed_users: [private]}
  lark: {enabled: false}
plugins:
  disabled: [platforms/weixin]
  enabled: [qqbot-platform]
"#,
    )
    .unwrap();
    fs::write(
        root.join("gateway.json"),
        r#"{"platforms":{"qqbot":{"home_channel":"private"}}}"#,
    )
    .unwrap();
    fs::write(root.join(".env"), "FEISHU_APP_SECRET=private\nLARK_APP_ID=private\nWEIXIN_TOKEN=private\nQQ_CLIENT_SECRET=private\nQQBOT_HOME_CHANNEL=private\nDINGTALK_CLIENT_ID=private\n").unwrap();
    fs::create_dir_all(root.join("plugins/yuanbao")).unwrap();
    let preview = preview_upstream_profile(root).unwrap();
    assert!(!serde_json::to_string(&preview).unwrap().contains("private"));
    let (_dir, library) = library();
    let report = library.import_upstream_profile(root, &preview).unwrap();
    let rows = &report.pending;
    assert!(!serde_json::to_string(rows).unwrap().contains("private"));
    assert_eq!(
        rows.iter()
            .filter(|r| r.origin.starts_with("upstream:platform:"))
            .count(),
        6
    );
    for (key, expected) in [
        (
            "feishu",
            &[
                "gateway.platforms.feishu (enabled, home_channel, domain)",
                "platforms.lark (disabled)",
            ][..],
        ),
        (
            "weixin",
            &[
                "gateway.weixin (disabled, allowed_users count=1, dm_policy=pairing, group_policy)",
                "plugins.disabled",
            ],
        ),
        (
            "qqbot",
            &[
                "platforms.qqbot (group_allowed_users count=1, app_id)",
                "gateway.json platforms.qqbot (home_channel)",
                "plugins.enabled",
            ],
        ),
        ("wecom_callback", &["gateway.wecom_callback", "Labs"]),
        ("dingtalk", &[".env", "Labs"]),
        ("yuanbao", &["plugins/yuanbao", "Labs"]),
    ] {
        let row = rows
            .iter()
            .find(|r| r.origin == format!("upstream:platform:{key}"))
            .unwrap();
        assert_eq!(row.disposition, Disposition::Skip);
        assert!(row.destination.is_none());
        assert!(row.reason.contains("inactive"));
        assert!(
            expected.iter().all(|s| row.reason.contains(s)),
            "{}",
            row.reason
        );
        let supported = matches!(key, "feishu" | "weixin" | "qqbot");
        assert_eq!(row.reason.contains("Package not installed"), supported, "{}", row.reason);
        assert_eq!(
            row.reason.contains("Nothing is restored or enabled here."),
            supported,
            "{}",
            row.reason
        );
        assert_eq!(
            row.reason.contains(
                "reauthorize only when a compatible transport is available. Mercury has no live adapter for it."
            ),
            supported,
            "{}",
            row.reason
        );
        assert_eq!(
            row.reason.contains("Nothing is restored, enabled or reauthorized for it"),
            !supported,
            "{}",
            row.reason
        );
    }
    for var in [
        "FEISHU_APP_SECRET",
        "LARK_APP_ID",
        "WEIXIN_TOKEN",
        "QQ_CLIENT_SECRET",
        "QQBOT_HOME_CHANNEL",
    ] {
        let secret = rows.iter().find(|r| r.label == var).unwrap();
        assert_eq!(secret.disposition, Disposition::SignIn);
        assert!(secret.reason.contains(
            "Nothing is restored or enabled here. Review the"
        ));
        assert!(secret.reason.contains(
            "reauthorize only when a compatible transport is available. No value transfers."
        ));
    }
    for path in [
        ".env",
        "plugins",
        "messaging-platforms.json",
        "gateway.json",
    ] {
        assert!(!library.root().join(path).exists(), "{path}");
    }
    fs::write(root.join("gateway.json"), "{}").unwrap();
    assert!(library.import_upstream_profile(root, &preview).is_err());
}

#[test]
fn messaging_review_rejects_changed_legacy_binding_values() {
    for platform in ["feishu", "weixin", "qqbot"] {
        let source = tempfile::tempdir().unwrap();
        let root = source.path();
        fs::write(root.join("config.yaml"), "{}").unwrap();
        let gateway = root.join("gateway.json");
        let write_binding = |value: &str| {
            let platforms = BTreeMap::from([(
                platform,
                serde_json::json!({"account_id": value, "home_channel": value}),
            )]);
            fs::write(
                &gateway,
                serde_json::to_vec(&serde_json::json!({"platforms": platforms})).unwrap(),
            )
            .unwrap();
        };
        write_binding("private-original");
        let reviewed = preview_upstream_profile(root).unwrap();

        write_binding("private-replacement");
        let current = preview_upstream_profile(root).unwrap();
        assert_eq!(current.items, reviewed.items);
        let (_directory, target) = library();
        let error = target.import_upstream_profile(root, &reviewed).unwrap_err();
        assert!(error.to_string().contains("changed after it was previewed"));
        assert_ne!(
            current.profile_text_digests.get("gateway.json"),
            reviewed.profile_text_digests.get("gateway.json")
        );

        let report = target.import_upstream_profile(root, &current).unwrap();
        for rows in [&current.items, &report.pending] {
            assert!(!serde_json::to_string(rows).unwrap().contains("private-"));
            let binding = rows
                .iter()
                .find(|row| row.origin == format!("upstream:platform:{platform}"))
                .unwrap();
            assert_eq!(binding.disposition, Disposition::Skip);
            assert!(binding.destination.is_none());
        }
        assert!(!target.root().join("gateway.json").exists());
        assert!(!target.root().join("messaging-platforms.json").exists());
        assert!(!target.root().join("plugins").exists());
    }
}

#[test]
fn messaging_review_identifies_conflicting_source_aliases_without_copying_other_names() {
    let source = tempfile::tempdir().unwrap();
    let root = source.path();
    fs::write(
        root.join("config.yaml"),
        "plugins: {enabled: [platforms/lark, private, feishu, feishu], disabled: [lark-platform]}",
    )
    .unwrap();
    let preview = preview_upstream_profile(root).unwrap();
    let (_dir, target) = library();
    let report = target.import_upstream_profile(root, &preview).unwrap();
    for items in [&preview.items, &report.pending] {
        let mut rows = items.iter().filter(|r| r.origin == "upstream:platform:feishu");
        let row = rows.next().unwrap();
        assert!(rows.next().is_none());
        assert!(row.reason.contains("plugins.enabled (feishu, platforms/lark)"));
        assert!(row.reason.contains("plugins.disabled (lark-platform)"));
        assert!(row.reason.contains("conflicting enabled and disabled entries"));
        assert!(!row.reason.contains("private"));
        assert_eq!(row.disposition, Disposition::Skip);
        assert!(row.destination.is_none());
    }
    assert!(!target.root().join("plugins").exists());
}

#[test]
fn messaging_review_finds_package_directories_without_config_or_credentials() {
    let source = tempfile::tempdir().unwrap();
    let root = source.path();
    fs::write(root.join("config.yaml"), "{}").unwrap();
    for name in ["platforms/lark", "feishu-platform", "weixin-platform", "platforms/qqbot",
        "platforms/wecom_callback", "dingtalk-platform", "platforms/yuanbao", "unrelated-platform"] {
        fs::create_dir_all(root.join("plugins").join(name)).unwrap();
    }
    fs::write(root.join("plugins/lark"), "not a package").unwrap();
    let preview = preview_upstream_profile(root).unwrap();
    let (_dir, target) = library();
    let report = target.import_upstream_profile(root, &preview).unwrap();
    for rows in [&preview.items, &report.pending] {
        let bindings: Vec<_> = rows.iter().filter(|i| i.origin.starts_with("upstream:platform:")).collect();
        assert_eq!(bindings.len(), 6);
        for (key, path, labs) in [
            ("feishu", "plugins/platforms/lark", false),
            ("qqbot", "plugins/platforms/qqbot", false),
            ("weixin", "plugins/weixin-platform", false),
            ("wecom_callback", "plugins/platforms/wecom_callback", true),
            ("dingtalk", "plugins/dingtalk-platform", true),
            ("yuanbao", "plugins/platforms/yuanbao", true),
        ] {
            let row = bindings.iter().find(|r| r.origin == format!("upstream:platform:{key}")).unwrap();
            assert!(row.reason.contains(path));
            assert_eq!(row.reason.contains("Labs"), labs);
            assert_eq!(row.disposition, Disposition::Skip);
            assert!(row.destination.is_none());
        }
        assert!(bindings.iter().any(|r| r.reason.contains("plugins/feishu-platform")));
        assert!(!bindings.iter().any(|r| r.reason.contains("plugins/lark")));
    }
    for item in preview.items.iter().filter(|item| item.reason.contains("Labs")) {
        assert!(
            report.pending.contains(item),
            "Labs bindings must keep their preview unchanged without catalog advice for {}",
            item.origin
        );
    }
    assert!(!target.root().join("plugins").exists());
    fs::create_dir_all(root.join("plugins/qqbot-platform")).unwrap();
    assert!(target.import_upstream_profile(root, &preview).is_err());
}

#[test]
fn feishu_and_lark_share_one_review_without_hiding_conflicting_account_or_chat_settings() {
    let source = tempfile::tempdir().unwrap();
    let root = source.path();
    fs::write(root.join("gateway.json"), r#"{"platforms":{"feishu":{
        "account_id":"private-a","app_id":"private-app","home_channel":"private-chat"}}}"#).unwrap();
    let config = root.join("config.yaml");
    let mut aligned = None;
    for (account, channel, expected) in [
        ("private-a", "private-chat", None),
        ("''", "private-chat", None),
        ("private-b", "private-chat", Some("(account_id)")),
        ("private-a", "private-other", Some("(home_channel)")),
        ("private-b", "private-other", Some("(account_id, home_channel)")),
    ] {
        fs::write(&config, format!(
            "gateway:\n  platforms:\n    lark:\n      account_id: {account}\n      extra: {{account_id: private-shadowed, app_id: private-app, home_channel: {channel}}}\n"
        )).unwrap();
        let preview = preview_upstream_profile(root).unwrap();
        let (_dir, target) = library();
        if expected.is_some() {
            assert!(target.import_upstream_profile(root, aligned.as_ref().unwrap()).is_err());
        } else if aligned.is_none() {
            aligned = Some(preview.clone());
        }
        let report = target.import_upstream_profile(root, &preview).unwrap();
        for items in [&preview.items, &report.pending] {
            let bindings = items.iter().filter(|r| r.origin.starts_with("upstream:platform:")).collect::<Vec<_>>();
            assert_eq!(bindings.len(), 1);
            let binding = bindings[0];
            assert_eq!(binding.origin, "upstream:platform:feishu");
            assert_eq!(binding.disposition, Disposition::Skip);
            assert!(binding.destination.is_none());
            assert!(!serde_json::to_string(items).unwrap().contains("private-"));
            assert!(binding.reason.contains("gateway.json platforms.feishu"));
            assert!(binding.reason.contains("gateway.platforms.lark"));
            assert_eq!(binding.reason.contains("conflicting Feishu/Lark settings"), expected.is_some());
            if let Some(fields) = expected {
                assert!(binding.reason.contains(&format!("settings {fields}")), "{}", binding.reason);
            }
        }
        assert!(report.pending.iter().any(|row| row.reason.contains("Package not installed")));
        assert!(!target.root().join("messaging-platforms.json").exists());
    }
}

#[test]
fn messaging_review_separates_weixin_and_qq_bot_routing_conflicts() {
    let source = tempfile::tempdir().unwrap();
    let root = source.path();
    fs::write(root.join("gateway.json"), r#"{"platforms":{
        "weixin":{"account_id":"private-wx","home_channel":"private-group"},
        "qqbot":{"app_id":"private-app","home_channel":"private-room"},
        "feishu":{"domain":"private-origin"},
        "wecom":{"account_id":"private-old"}}}"#).unwrap();
    for (account, app, chat, wx, qq) in [
        ("private-wx", "private-app", "private-room", false, false),
        ("private-other", "private-app", "private-room", true, false),
        ("private-wx", "private-new", "private-other", false, true),
        ("private-other", "private-new", "private-other", true, true),
    ] {
        fs::write(root.join("config.yaml"), format!(r#"
platforms:
  weixin: {{extra: {{account_id: {account}}}, home_channel: private-group}}
  lark: {{domain: private-moved}}
  wecom: {{account_id: private-other}}
gateway:
  qqbot: {{app_id: {app}, extra: {{home_channel: {chat}}}}}
"#)).unwrap();
        let preview = preview_upstream_profile(root).unwrap();
        let (_dir, target) = library();
        let report = target.import_upstream_profile(root, &preview).unwrap();
        for items in [&preview.items, &report.pending] {
            assert!(!serde_json::to_string(items).unwrap().contains("private-"));
            for (key, warning, conflict) in [
                ("weixin", "conflicting Weixin settings (account_id)", wx),
                ("qqbot", "conflicting QQ Bot settings (app_id, home_channel)", qq),
                ("feishu", "conflicting Feishu/Lark settings (domain)", true),
                ("wecom", "conflicting WeCom settings", false),
            ] {
                let origin = format!("upstream:platform:{key}");
                let row = items.iter().find(|row| row.origin == origin).unwrap();
                assert_eq!(row.reason.contains("conflicting"), conflict, "{}", row.reason);
                assert_eq!(row.reason.contains(warning), conflict, "{}", row.reason);
                assert_eq!(row.disposition, Disposition::Skip);
                assert!(row.destination.is_none());
            }
        }
        assert!(!target.root().join("messaging-platforms.json").exists());
    }
}

#[test]
fn messaging_review_compares_access_policies_without_disclosing_members() {
    let source = tempfile::tempdir().unwrap();
    let root = source.path();
    fs::write(root.join("gateway.json"), r#"{"platforms":{
        "feishu":{"allowed_users":["private-a","private-b"],"dm_policy":"allowlist"},
        "weixin":{"group_allowed_users":["private-group"],"group_policy":"disabled"},
        "qqbot":{"allowed_users":["private-a","private-b"],"group_policy":"pairing"}
    }}"#).unwrap();
    fs::write(root.join("config.yaml"), r#"
gateway:
  platforms:
    lark:
      extra: {allowed_users: [private-a, private-c], dm_policy: open}
    weixin: {group_allowed_users: [], group_policy: open}
    qqbot: {allowed_users: [private-b, private-a, private-a], group_policy: pairing}
"#).unwrap();

    let preview = preview_upstream_profile(root).unwrap();
    let (_dir, target) = library();
    let report = target.import_upstream_profile(root, &preview).unwrap();
    for items in [&preview.items, &report.pending] {
        assert!(!serde_json::to_string(items).unwrap().contains("private-"));
        for (key, fields) in [
            ("feishu", Some("(dm_policy, allowed_users)")),
            ("weixin", Some("(group_policy, group_allowed_users)")),
            ("qqbot", None),
        ] {
            let origin = format!("upstream:platform:{key}");
            let row = items.iter().find(|row| row.origin == origin).unwrap();
            assert_eq!(row.reason.contains("conflicting"), fields.is_some(), "{}", row.reason);
            if let Some(fields) = fields {
                assert!(row.reason.contains(fields), "{}", row.reason);
            }
            assert_eq!(row.disposition, Disposition::Skip);
            assert!(row.destination.is_none());
        }
    }
    assert!(!target.root().join("messaging-platforms.json").exists());
}

#[test]
fn messaging_review_reports_invalid_gateway_shapes_and_ignores_unrelated_plugins() {
    let source = tempfile::tempdir().unwrap();
    let root = source.path();
    fs::write(root.join("config.yaml"), "plugins: {enabled: [unrelated]}").unwrap();
    fs::write(root.join(".env"), "export\tQQ_APP_ID=private\nexported=other").unwrap();
    let (_dir, target) = library();
    for (gateway, invalid) in [("[]", true), (r#"{"platforms":[]}"#, true), ("{}", false)] {
        fs::write(root.join("gateway.json"), gateway).unwrap();
        let preview = preview_upstream_profile(root).unwrap();
        let report = target.import_upstream_profile(root, &preview).unwrap();
        let rows = report.pending;
        assert_eq!(rows.iter().any(|i| i.label == "gateway.json"), invalid);
        assert!(rows.iter().any(|i| i.label == "QQ_APP_ID"));
        assert!(rows.iter().any(|i| i.label == "exported"));
        assert!(!rows.iter().any(|i| i.reason.contains("plugins.enabled")));
        let bindings: Vec<_> = rows.iter().filter_map(|i| i.origin.strip_prefix("upstream:platform:")).collect();
        assert_eq!(bindings, ["qqbot"]);
    }
}

#[test]
fn messaging_review_redacts_multiline_credentials_and_detects_policy_changes() {
    let source = tempfile::tempdir().unwrap();
    let root = source.path();
    let config = root.join("config.yaml");
    fs::write(
        &config,
        "plugins: {disabled: [platforms/lark]}\ngateway: {weixin: {dm_policy: allowlist}}",
    )
    .unwrap();
    fs::create_dir_all(root.join("plugins/lark")).unwrap();
    fs::write(root.join("gateway.json"), "{private").unwrap();
    fs::write(
        root.join(".env"),
        r#"WEIXIN_TOKEN="first\"part
private==
last"
OTHER='test
private2=='
PUBLIC=ok
"#,
    )
    .unwrap();
    let preview = preview_upstream_profile(root).unwrap();
    let (_directory, target) = library();
    let report = target.import_upstream_profile(root, &preview).unwrap();
    for items in [&preview.items, &report.pending] {
        assert!(!serde_json::to_string(items).unwrap().contains("private"));
        assert!(items.iter().any(|i| i.origin == "upstream:secret:PUBLIC"));
        assert!(
            items
                .iter()
                .any(|i| i.label == "gateway.json" && i.reason.contains("Correct"))
        );
        assert!(items.iter().any(|i| i.reason.contains("plugins/lark") && i.reason.contains("plugins.disabled")));
    }
    fs::write(
        config,
        "plugins: {disabled: [platforms/lark]}\ngateway: {weixin: {dm_policy: open}}",
    )
    .unwrap();
    assert!(target.import_upstream_profile(root, &preview).is_err());
}

#[test]
fn messaging_review_uses_only_this_profiles_catalog_and_verified_installation() {
    use crate::MessagingPackageStatus as Package;
    use mercury_engine::plugins::{Installed, PluginProvenance, PluginSource, updates};
    let source = tempfile::tempdir().unwrap();
    fs::write(
        source.path().join("config.yaml"),
        "plugins: {enabled: [feishu]}",
    )
    .unwrap();
    let preview = preview_upstream_profile(source.path()).unwrap();
    let reason = |target: &Library| {
        target
            .import_upstream_profile(source.path(), &preview)
            .unwrap()
            .pending
            .into_iter()
            .find(|r| r.origin == "upstream:platform:feishu")
            .unwrap()
            .reason
    };
    let (_dir, target) = library();
    let root = target.root();
    let checkout = root.join("plugins/feishu");
    fs::create_dir_all(&checkout).unwrap();
    let index = root.join("plugins/installed.json");
    fs::write(&index, "invalid").unwrap();
    assert!(reason(&target).contains("Cannot verify"));
    assert_eq!(Package::inspect(root, "lark"), Some(Package::IndexError));
    let row = updates::catalog(root)
        .into_iter()
        .find(|r| r.name == "feishu")
        .unwrap();
    let pin = PluginSource::from_catalog(&row.entry).unwrap();
    fs::write(checkout.join("plugin.json"), r#"{"name":"feishu"}"#).unwrap();
    let mut plugin = Installed {
        name: row.name,
        version: "2.0.1".into(),
        sha: pin.commit.clone(),
        provenance: Some(PluginProvenance::capture(pin, &checkout, &[], None).unwrap()),
        ..Installed::default()
    };
    for (enabled, expected) in [(false, "stays disabled"), (true, "already enabled")] {
        plugin.enabled = enabled;
        let bytes = serde_json::to_vec(&[&plugin]).unwrap();
        fs::write(&index, &bytes).unwrap();
        assert!(reason(&target).contains(expected));
        let status = if enabled { Package::Enabled } else { Package::Disabled };
        assert_eq!(Package::inspect(root, "feishu"), Some(status));
        assert_eq!(Package::inspect(root, "lark"), Some(status));
        assert_eq!(
            Package::inspect_with_version(root, "lark"),
            Some((status, enabled.then(|| plugin.version.clone())))
        );
        assert_eq!(fs::read(&index).unwrap(), bytes);
    }
    // A trusted first entry cannot resolve conflicting installation records.
    let mut duplicate = plugin.clone();
    duplicate.enabled = false;
    for entries in [[&plugin, &duplicate], [&duplicate, &plugin]] {
        let bytes = serde_json::to_vec(&entries).unwrap();
        fs::write(&index, &bytes).unwrap();
        let message = reason(&target);
        assert!(message.contains("Multiple installation records"), "{message}");
        assert_eq!(Package::inspect(root, "lark"), Some(Package::DuplicateInstall));
        assert!(!message.contains("Reviewed package"));
        assert_eq!(fs::read(&index).unwrap(), bytes);
    }
    // Duplicates for an unrelated plugin do not change this connection's review.
    duplicate.name = "other".into();
    let bytes = serde_json::to_vec(&[&plugin, &duplicate, &duplicate]).unwrap();
    fs::write(&index, &bytes).unwrap();
    assert!(reason(&target).contains("already enabled"));

    // A missing status on a fresh install is normal. A broken one cannot
    // show whether a previously trusted package has since been withdrawn.
    let status = root.join("plugins/auto-update.json");
    fs::write(&status, "private-catalog-failure").unwrap();
    let message = reason(&target);
    assert!(message.contains("Cannot verify catalog withdrawals"), "{message}");
    assert_eq!(Package::inspect(root, "feishu"), Some(Package::CatalogError));
    assert!(!message.contains("private-catalog-failure"));
    assert!(!message.contains("Reviewed package"));
    assert_eq!(fs::read_to_string(&status).unwrap(), "private-catalog-failure");
    fs::remove_file(&status).unwrap();
    fs::create_dir(&status).unwrap();
    assert!(reason(&target).contains("Cannot verify catalog withdrawals"));
    fs::remove_dir(&status).unwrap();
    assert!(reason(&target).contains("already enabled"));
    // The installed copy matches the bundled pin. A corrupt newer catalog
    // must not turn that old match into approval.
    let cache = root.join("plugins/catalog.json.gz");
    fs::write(&cache, b"private-cache-failure").unwrap();
    let message = reason(&target);
    assert!(message.contains("Cannot verify catalog"), "{message}");
    assert!(!message.contains("private-cache-failure"));
    assert!(!message.contains("Reviewed package"));
    assert_eq!(fs::read(&cache).unwrap(), b"private-cache-failure");
    fs::remove_file(cache).unwrap();
    assert!(reason(&target).contains("already enabled"));
    assert_eq!(fs::read(&index).unwrap(), bytes);
    let (_other, other) = library();
    assert!(reason(&other).contains("Package not installed"));
    assert_eq!(Package::inspect(other.root(), "lark"), Some(Package::Missing));
    let mut previous = plugin.clone();
    previous.sha = "1".repeat(40);
    previous.provenance.as_mut().unwrap().source.commit = previous.sha.clone();
    assert_eq!(mercury_engine::plugins::provenance_status(root, &previous).state,
        mercury_engine::plugins::ProvenanceState::Trusted);
    fs::write(&index, serde_json::to_vec(&[previous]).unwrap()).unwrap();
    assert!(reason(&target).contains("Check the catalog pin"));
    fs::write(&index, serde_json::to_vec(&[plugin]).unwrap()).unwrap();
    fs::write(checkout.join("changed"), "drift").unwrap();
    assert!(reason(&target).contains("Check the catalog pin"));
    assert_eq!(Package::inspect(root, "feishu"), Some(Package::Unverified));
    updates::save_status(
        root,
        &updates::Status {
            withdrawn: vec![updates::Withdrawn {
                name: "feishu".into(),
                reason: String::new(),
            }],
            ..Default::default()
        },
    )
    .unwrap();
    assert!(reason(&target).contains("Package unavailable in this profile's catalog"));
    assert_eq!(Package::inspect(root, "lark"), Some(Package::Unavailable));
}

#[test]
fn a_reviewed_plan_brings_projects_and_conversations_and_reports_the_rest() {
    let fixture = profile();
    fs::write(fixture.root.join("attachments/unlinked.txt"), "A file without a conversation reference").unwrap();
    let (_directory, library) = library();
    let preview = preview_upstream_profile(&fixture.root).unwrap();
    let report = library
        .import_upstream_profile(&fixture.root, &preview)
        .unwrap();

    let names: Vec<_> = report
        .projects
        .iter()
        .map(|project| project.name.as_str())
        .collect();
    assert_eq!(
        names,
        ["Site", "Tools"],
        "only folders that exist become projects"
    );
    let mut imported: Vec<_> = report.conversations.iter().map(origin).collect();
    imported.sort();
    assert_eq!(
        imported,
        ["branch", "root"],
        "a continuation joins its conversation; a subagent run stays behind"
    );

    let root = report
        .conversations
        .iter()
        .find(|report| origin(report) == "root")
        .unwrap();
    let site = report
        .projects
        .iter()
        .find(|project| project.name == "Site")
        .unwrap();
    assert_eq!(root.session.project_id.as_deref(), Some(site.id.as_str()));
    assert_eq!(
        library
            .workspace_for_session(&root.session.id)
            .unwrap()
            .as_deref(),
        Some(site.path.as_path())
    );
    let branch = report
        .conversations
        .iter()
        .find(|report| origin(report) == "branch")
        .unwrap();
    assert_eq!(
        branch.session.project_id, None,
        "a conversation with no project folder is unassigned"
    );

    let directory = root.archive_path.parent().unwrap();
    let (history, _) = mercury_engine::read_conversation(directory).unwrap();
    let attachment = history.turns.iter().flat_map(|turn| &turn.attachments).next().unwrap();
    assert_eq!(attachment.name, "diagram.png");
    assert_eq!(attachment.data(directory).unwrap(), b"png bytes");
    assert!(!report.pending.iter().any(|item| item.origin == "upstream:file:attachments/diagram.png"));
    assert!(report.pending.iter().any(|item| item.origin == "upstream:file:attachments/unlinked.txt"));
    assert!(report.copied.iter().any(|item| item.kind == PreviewKind::Persona));

    let pending: Vec<_> = report.pending.iter().map(|item| item.kind).collect();
    for kind in [
        PreviewKind::Attachment,
        PreviewKind::Skill,
        PreviewKind::Routine,
        PreviewKind::Credential,
    ] {
        assert!(
            pending.contains(&kind),
            "{kind:?} is reported as pending: {pending:?}"
        );
    }
    assert!(
        report
            .pending
            .iter()
            .all(|item| item.disposition != Disposition::Skip)
    );
}

#[test]
fn importing_again_reuses_what_the_first_import_made() {
    let fixture = profile();
    let (_directory, library) = library();
    let preview = preview_upstream_profile(&fixture.root).unwrap();
    let first = library
        .import_upstream_profile(&fixture.root, &preview)
        .unwrap();
    let second = library
        .import_upstream_profile(&fixture.root, &preview)
        .unwrap();

    assert!(
        second
            .conversations
            .iter()
            .all(|report| report.already_imported)
    );
    let ids = |report: &ProfileImportReport| {
        let mut ids: Vec<_> = report
            .conversations
            .iter()
            .map(|report| report.session.id.clone())
            .collect();
        ids.sort();
        ids
    };
    assert_eq!(ids(&first), ids(&second));
    assert_eq!(
        library.sessions(None).unwrap().len(),
        first.conversations.len()
    );
    assert_eq!(library.projects().unwrap(), first.projects);
    assert!(!second.pending.iter().any(|item| item.origin == "upstream:file:attachments/diagram.png"));
}

#[test]
fn interrupted_attachment_copy_never_publishes_an_incomplete_chat() {
    let fixture = profile();
    let (_dir, library) = library();
    let diagram = fixture.root.join("attachments/diagram.png");
    let preview = preview_upstream_profile(&fixture.root).unwrap();
    let source = UpstreamHistory::open(&fixture.root.join("state.db")).unwrap();
    // Simulate the source changing after the second preview, during the copy.
    for changed in [None, Some(b"PNG BYTES")] {
        match changed {
            None => fs::remove_file(&diagram).unwrap(),
            Some(bytes) => fs::write(&diagram, bytes).unwrap(),
        }
        let mode = ImportMode::Profile { attachments: &preview.attachment_digests, remap_existing: false };
        let result = library.copy_upstream(&source, "root", None, mode);
        let error = result.expect_err("a reviewed file must survive the copy");
        assert!(format!("{error:#}").contains("diagram.png"));
        assert!(library.sessions(None).unwrap().is_empty());
        assert_eq!(fs::read_dir(library.root().join("sessions")).unwrap().count(), 0);
    }
    fs::write(diagram, b"png bytes").unwrap();
    let report = library.import_upstream_profile(&fixture.root, &preview).unwrap();
    assert!(report.conversations.iter().all(|chat| !chat.already_imported));
    assert!(!report.pending.iter().any(|item| item.origin.ends_with("/diagram.png")));
}

#[test]
fn interrupted_catalog_publication_recovers_one_copy_on_restart() {
    let fixture = profile();
    let (_dir, library) = library();
    let root = library.root().to_owned();
    let preview = preview_upstream_profile(&fixture.root).unwrap();
    let db = db::open(&root).unwrap();
    db.execute_batch(
        "CREATE TRIGGER interrupt_import BEFORE INSERT ON records
         WHEN NEW.document = 'catalog' AND NEW.kind = 'session' AND instr(NEW.body, 'Plan the launch')
         BEGIN SELECT RAISE(ABORT, 'interrupted catalog publication'); END;
         CREATE TRIGGER interrupt_cleanup BEFORE DELETE ON conversations
         BEGIN SELECT RAISE(ABORT, 'interrupted cleanup'); END;"
    ).unwrap();
    let error = library.import_upstream_profile(&fixture.root, &preview).unwrap_err();
    assert!(format!("{error:#}").contains("interrupted catalog publication"));
    assert!(format!("{error:#}").contains("interrupted cleanup"));
    drop(library);

    // A blocked cleanup must not keep the operator out of the rest of the profile.
    let recovered = Library::open(&root).unwrap();
    db.execute_batch("DROP TRIGGER interrupt_import; DROP TRIGGER interrupt_cleanup").unwrap();
    drop(db);
    let report = recovered.import_upstream_profile(&fixture.root, &preview).unwrap();
    let chat = report.conversations.iter().find(|r| origin(r) == "root").unwrap();
    let dir = chat.archive_path.parent().unwrap();
    let (history, _) = mercury_engine::read_conversation(dir).unwrap();
    let files: Vec<_> = history.turns.iter().flat_map(|t| &t.attachments).collect();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].data(dir).unwrap(), b"png bytes");
    assert_eq!(fs::read(fixture.root.join("attachments/diagram.png")).unwrap(), b"png bytes");
    let count = recovered.sessions(None).unwrap().len();
    assert_eq!(count, 2);
    assert_eq!(fs::read_dir(root.join("sessions")).unwrap().count(), count);
    let rows: i64 = db::open(&root).unwrap()
        .query_row("SELECT count(*) FROM conversations", [], |row| row.get(0)).unwrap();
    assert_eq!(rows, count as i64);
}

#[cfg(windows)]
#[test]
fn interrupted_copy_with_an_open_file_keeps_saved_chats_available() {
    use std::os::windows::fs::OpenOptionsExt;
    let fixture = profile();
    let (_dir, library) = library();
    let root = library.root().to_owned();
    let saved = library.create_session(None, Some("Saved chat")).unwrap();
    let preview = preview_upstream_profile(&fixture.root).unwrap();

    // Model a stopped importer and a reader that still has its attachment open.
    let id = new_id("chat");
    library.with_catalog(true, |catalog| {
        catalog.pending_import = Some(id.clone());
        Ok(())
    }).unwrap();
    let staging = library.create_directory(&id).unwrap();
    fs::create_dir(staging.join("attachments")).unwrap();
    let file = staging.join("attachments/partial");
    fs::write(&file, b"partial").unwrap();
    let reader = OpenOptions::new().read(true).share_mode(3).open(&file).unwrap();
    drop(library);

    let reopened = Library::open(&root).unwrap();
    let error = reopened.import_upstream_profile(&fixture.root, &preview).unwrap_err();
    assert!(format!("{error:#}").contains("Close files in the unfinished chat"));
    assert_eq!(reopened.session(&saved.id).unwrap().title, "Saved chat");
    drop(reader);
    let report = reopened.import_upstream_profile(&fixture.root, &preview).unwrap();
    assert_eq!(report.conversations.len(), 2);
    assert!(!staging.exists());
    assert_eq!(reopened.sessions(None).unwrap().len(), 3);
}

#[test]
fn interrupted_profile_staging_keeps_later_turns_and_one_paused_routine() {
    let fixture = profile();
    fs::write(fixture.root.join("cron/jobs.json"),
        r#"{"jobs":[{"id":"daily","prompt":"Daily brief","schedule":"0 8 * * *"}]}"#,
    ).unwrap();
    let (_dir, library) = library();
    let root = library.root().to_owned();
    let preview = preview_upstream_profile(&fixture.root).unwrap();
    // Stop after chat publication but before the profile files and routines are staged.
    let blocker = root.join("SOUL.md");
    fs::create_dir(&blocker).unwrap();
    let error = library.import_upstream_profile(&fixture.root, &preview).unwrap_err();
    assert!(format!("{error:#}").contains("SOUL.md"));
    let chats = library.sessions(None).unwrap();
    let chat = chats.iter().find(|c| c.title == "Plan the launch").unwrap();
    let (writer, mut history) = mercury_engine::ConversationWriter::open(&chat.directory).unwrap();
    history.turns.push(Turn {
        prompt: "After import".into(), model: "test".into(), status: Status::Complete,
        context: String::new(), entries: vec![], message_times: vec![], attachments: vec![],
    });
    writer.save(&history).unwrap();
    drop(writer);
    drop(library);

    fs::remove_dir(blocker).unwrap();
    for _ in 0..2 {
        let recovered = Library::open(&root).unwrap();
        let report = recovered.import_upstream_profile(&fixture.root, &preview).unwrap();
        assert_eq!(report.conversations.len(), 2);
        assert!(report.conversations.iter().all(|r| r.already_imported));
        assert_eq!(report.routines.len(), 1);
    }
    let saved = mercury_engine::read_history(&chat.directory).unwrap();
    assert_eq!(saved.turns.len(), history.turns.len());
    assert_eq!(saved.turns.last().unwrap().prompt, "After import");
    let jobs = mercury_engine::cron::Store::open_view(&root).unwrap().jobs().unwrap();
    assert_eq!(jobs.len(), 1);
    assert!(jobs[0].import_review_pending() && !jobs[0].enabled && jobs[0].next_run_at.is_none());
}

#[test]
fn cutover_archive_restores_the_chat_and_leaves_the_original_source_intact() {
    let fixture = profile();
    let snapshot = fs::read(fixture.root.join("state.db")).unwrap();
    let preview = preview_upstream_profile(&fixture.root).unwrap();
    let (dir, registry) = library();
    let profile = registry.create_profile("cutover").unwrap();
    let library = Library::open(&profile.path).unwrap();
    let report = library.import_upstream_profile(&fixture.root, &preview).unwrap();
    let chat = report.conversations.iter().find(|r| origin(r) == "root").unwrap();
    let workspace = library.workspace_for_session(&chat.session.id).unwrap();
    assert!(workspace.is_some());
    fs::write(profile.path.join("mercury.db.notes"), b"cutover notes").unwrap();
    let backup = dir.path().join("cutover.mercury-profile.tar.gz");
    registry.export_profile("cutover", &backup).unwrap();

    let target = Library::open(dir.path().join("restored")).unwrap();
    let name = target.import_profile(&backup).unwrap();
    let restored = Library::open(target.profile_path(&name).unwrap()).unwrap();
    assert_eq!(fs::read(restored.root().join("mercury.db.notes")).unwrap(), b"cutover notes");
    assert_eq!(restored.workspace_for_session(&chat.session.id).unwrap(), workspace);
    let directory = restored.session_dir(&chat.session.id).unwrap();
    let history = mercury_engine::read_history(&directory).unwrap();
    let attachment = history.turns.iter().flat_map(|turn| &turn.attachments).next().unwrap();
    assert_eq!(attachment.data(&directory).unwrap(), b"png bytes");
    assert_eq!(preview_upstream_profile(&fixture.root).unwrap(), preview);
    assert_eq!(fs::read(fixture.root.join("state.db")).unwrap(), snapshot);
}

#[test]
fn changing_attachment_bytes_requires_review_again() {
    let fixture = profile();
    let (_directory, library) = library();
    let reviewed = preview_upstream_profile(&fixture.root).unwrap();
    fs::write(fixture.root.join("attachments/diagram.png"), "PNG BYTES").unwrap();

    let error = library.import_upstream_profile(&fixture.root, &reviewed).unwrap_err();
    assert!(error.to_string().contains("Review the new preview"));
    assert!(library.sessions(None).unwrap().is_empty());
}

#[test]
fn an_unavailable_workspace_can_be_remapped_to_a_local_project() {
    let fixture = profile();
    let (_directory, library) = library();
    let missing = fixture.root.join("missing-workspace");
    let replacement = fixture.root.join("replacement-workspace");
    fs::create_dir(&replacement).unwrap();
    let database = Connection::open(fixture.root.join("state.db")).unwrap();
    database.execute("UPDATE sessions SET cwd = ?1 WHERE id = 'branch'", [missing.to_str().unwrap()]).unwrap();
    drop(database);
    let reviewed = preview_upstream_profile(&fixture.root).unwrap();
    let branch = reviewed.items.iter().find(|item| item.origin == "upstream:session:branch").unwrap();
    assert_eq!(branch.workspace.as_deref(), Some(missing.as_path()));
    assert!(branch.reason.contains("Remap the unavailable workspace"));
    let first = library.import_upstream_profile(&fixture.root, &reviewed).unwrap();
    let first = first.conversations.iter().find(|report| origin(report) == "branch").unwrap();
    assert!(first.session.project_id.is_none());
    assert!(first.warnings.iter().any(|warning| warning.starts_with("Choose a replacement")));
    let directory = library.session_dir(&first.session.id).unwrap();
    let (before, _) = mercury_engine::read_conversation(&directory).unwrap();
    let replacements = BTreeMap::from([(missing, replacement.canonicalize().unwrap())]);
    let active = mercury_engine::Session::open(&directory).unwrap();
    let error = library.import_upstream_profile_with_workspaces(&fixture.root, &reviewed, &replacements).unwrap_err();
    assert!(format!("{error:#}").contains("Close the imported chat"));
    assert!(library.workspace_for_session(&first.session.id).unwrap().is_none());
    drop(active);

    let report = library.import_upstream_profile_with_workspaces(&fixture.root, &reviewed, &replacements).unwrap();
    let branch = report.conversations.iter().find(|report| origin(report) == "branch").unwrap();
    assert!(branch.warnings.iter().all(|warning| !warning.starts_with("Choose a replacement")));
    assert_eq!(library.workspace_for_session(&branch.session.id).unwrap(), Some(replacement.canonicalize().unwrap()));
    assert_eq!(branch.session.id, first.session.id);
    let project_id = branch.session.project_id.as_ref().unwrap();
    assert_eq!(report.projects.iter().filter(|project| &project.id == project_id).count(), 1);
    assert_eq!(mercury_engine::read_conversation(&directory).unwrap().0, before);

    let _active = mercury_engine::Session::open(&directory).unwrap();
    library.import_upstream_profile_with_workspaces(&fixture.root, &reviewed, &replacements).unwrap();
    library.import_upstream_profile(&fixture.root, &reviewed).unwrap();
    assert_eq!(library.workspace_for_session(&branch.session.id).unwrap(), Some(replacement.canonicalize().unwrap()));
}

#[test]
fn a_folder_already_in_the_library_keeps_its_project_and_name() {
    let fixture = profile();
    let (_directory, library) = library();
    let preview = preview_upstream_profile(&fixture.root).unwrap();
    let folder = preview
        .items
        .iter()
        .find(|item| item.kind == PreviewKind::Project && item.label == "Site")
        .unwrap()
        .folders[0]
        .clone();
    let mine = library
        .create_project(&folder, Some("My site"), false)
        .unwrap();
    let report = library
        .import_upstream_profile(&fixture.root, &preview)
        .unwrap();
    assert!(report.projects.contains(&mine));
    assert_eq!(library.projects().unwrap().len(), 2);
}

#[test]
fn a_profile_that_changed_since_its_preview_is_not_imported() {
    let fixture = profile();
    let (_directory, library) = library();
    let preview = preview_upstream_profile(&fixture.root).unwrap();
    fs::create_dir_all(fixture.root.join("skills/new")).unwrap();
    fs::write(
        fixture.root.join("skills/new/SKILL.md"),
        "---\nname: new\n---\n",
    )
    .unwrap();
    let error = library
        .import_upstream_profile(&fixture.root, &preview)
        .unwrap_err();
    assert!(
        error.to_string().contains("changed after it was previewed"),
        "{error:#}"
    );
    assert!(library.sessions(None).unwrap().is_empty());
    assert!(library.projects().unwrap().is_empty());
}
