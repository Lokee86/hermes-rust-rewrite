use super::*;
use crate::settings::{McpToolFilter, ProfileSettings};
use serde_json::json;
use std::fs;

fn home() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

fn write(root: &Path, path: &str, body: &str) {
    let file = root.join(path);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, body).unwrap();
}

fn managed_pins(root: &Path, pins: Value) {
    write(root, MANAGED_DOCUMENT, &json!({ "pins": pins }).to_string());
}

fn remote_config(root: &Path, enabled: bool, origin: &str, pins: Value) {
    write(root, REMOTE_DOCUMENT, &json!({ "enabled": enabled, "origin": origin, "pins": pins }).to_string());
}

fn entry<'a>(report: &'a Report, key: &str) -> &'a Effective {
    report.entries.iter().find(|entry| entry.key == key).unwrap_or_else(|| panic!("{key} is reported"))
}

#[test]
fn only_a_missing_settings_file_counts_as_unsaved() {
    let home = home();
    assert!(ProfileSettings::saved_document(home.path()).unwrap().is_none());
    assert!(ProfileSettings::saved_document(&home.path().join("invalid\0path")).is_err());
    write(home.path(), "agent-settings.json", "{}");
    assert_eq!(ProfileSettings::saved_document(home.path()).unwrap(), Some(json!({})));
}

#[test]
fn a_profile_with_no_layers_reports_defaults_and_names_no_problem() {
    let home = home();
    let managed = Managed::load(home.path());
    assert!(managed.layers().is_empty());
    assert!(managed.problems().is_empty());

    let report = report(home.path()).unwrap();
    assert!(report.problems.is_empty());
    assert_eq!(
        (entry(&report, "approval_mode").value.clone(), entry(&report, "approval_mode").source.as_str()),
        (json!("smart"), "default"),
        "an unsaved setting is reported with the default it holds"
    );
    assert!(report.entries.iter().all(|entry| entry.source == "default"));
    assert!(!report.entries.iter().any(|entry| entry.key == "settings_version"), "the format version is not a setting");
    assert!(!report.entries.iter().any(|entry| entry.key == "memory_provider_revision"), "the memory revision is not a setting");
    assert!(!report.entries.iter().any(|entry| entry.key == "mcp_server_settings"), "an empty map is not a leaf");
}

#[test]
fn a_saved_setting_is_reported_as_the_profiles_own() {
    let home = home();
    ProfileSettings::update_dotted(home.path(), "timezone", json!("Australia/Sydney")).unwrap();
    let report = report(home.path()).unwrap();
    let timezone = entry(&report, "timezone");
    assert_eq!((timezone.value.clone(), timezone.source.as_str()), (json!("Australia/Sydney"), "profile"));
    assert_eq!(entry(&report, "approval_mode").source, "profile", "a saved file stores the value it holds");
}

#[test]
fn a_managed_pin_wins_over_the_saved_value_and_refuses_a_user_override() {
    let home = home();
    ProfileSettings::update_dotted(home.path(), "approval_mode", json!("off")).unwrap();
    managed_pins(home.path(), json!({ "approval_mode": "manual" }));

    assert_eq!(ProfileSettings::load(home.path()).unwrap().approval_mode, "manual", "the pin decides the effective value");
    let refused = format!("{:#}", ProfileSettings::update_dotted(home.path(), "approval_mode", json!("off")).unwrap_err());
    assert_eq!(refused, "Cannot set 'approval_mode': it is managed by managed/config.json and cannot be changed.");
    let refused = format!("{:#}", ProfileSettings::update(home.path(), &serde_json::Map::from_iter([("approval_mode".to_owned(), json!("off"))])).unwrap_err());
    assert_eq!(refused, "Cannot set 'approval_mode': it is managed by managed/config.json and cannot be changed.");

    let report = report(home.path()).unwrap();
    assert_eq!((entry(&report, "approval_mode").value.clone(), entry(&report, "approval_mode").source.as_str()), (json!("manual"), "managed/config.json"));

    ProfileSettings::update_dotted(home.path(), "timezone", json!("Australia/Sydney")).unwrap();
    let stored: Value = serde_json::from_str(&fs::read_to_string(home.path().join("agent-settings.json")).unwrap()).unwrap();
    assert_eq!(stored["approval_mode"], json!("off"), "an edit under a pin leaves the operator's own value stored");
    assert_eq!(stored["timezone"], json!("Australia/Sydney"), "the unpinned edit is stored");

    fs::remove_file(home.path().join(MANAGED_DOCUMENT)).unwrap();
    assert_eq!(ProfileSettings::load(home.path()).unwrap().approval_mode, "off", "removing the pin restores the operator's override");
}

#[test]
fn a_pin_on_a_nested_setting_leaves_its_siblings_to_the_operator() {
    let home = home();
    ProfileSettings::update(home.path(), &serde_json::Map::from_iter([("delegation".to_owned(), json!({ "roles": { "reviewer": { "max_depth": 2 } } }))])).unwrap();
    managed_pins(home.path(), json!({ "delegation.roles.reviewer.max_concurrent": 3 }));

    let settings = ProfileSettings::load(home.path()).unwrap();
    let reviewer = settings.delegation.roles.get("reviewer").expect("the operator's role survives");
    assert_eq!((reviewer.max_depth, reviewer.max_concurrent), (2, 3), "one leaf is pinned and its sibling stays the operator's");
    assert_eq!(settings.delegation.default_role, "default");

    let refused = format!("{:#}", ProfileSettings::update_dotted(home.path(), "delegation", json!({})).unwrap_err());
    assert!(refused.contains("Cannot set 'delegation': it is managed by managed/config.json"), "{refused}");
    let refused = format!("{:#}", ProfileSettings::update(home.path(), &serde_json::Map::from_iter([("delegation".to_owned(), json!({}))])).unwrap_err());
    assert!(refused.contains("Cannot set 'delegation': it is managed by managed/config.json"), "{refused}");
    let report = report(home.path()).unwrap();
    assert_eq!(entry(&report, "delegation.roles.reviewer.max_concurrent").source, "managed/config.json");
    assert_eq!(entry(&report, "delegation.roles.reviewer.max_depth").source, "profile");
}

#[test]
fn a_pinned_map_refuses_the_per_server_tools_write_under_it() {
    let home = home();
    managed_pins(home.path(), json!({ "mcp_server_settings": {} }));
    let refused = format!("{:#}", ProfileSettings::set_mcp_server_tools(home.path(), "https://gateway.example/mcp", McpToolFilter::default()).unwrap_err());
    assert_eq!(refused, "Cannot set 'mcp_server_settings.https://gateway.example/mcp.tools': it is managed by managed/config.json and cannot be changed.");
    assert!(!home.path().join("agent-settings.json").exists(), "a refused write stores nothing");
}

#[test]
fn a_pin_on_a_cleared_setting_keeps_the_operator_file_without_it() {
    let home = home();
    managed_pins(home.path(), json!({ "fallback_providers": [{ "provider": "chat", "model": "fixture-model" }] }));
    let settings = ProfileSettings::load(home.path()).unwrap();
    assert_eq!(settings.fallback_providers.as_ref().map(Vec::len), Some(1), "the pinned routes apply");

    ProfileSettings::update_dotted(home.path(), "timezone", json!("UTC")).unwrap();
    let stored: Value = serde_json::from_str(&fs::read_to_string(home.path().join("agent-settings.json")).unwrap()).unwrap();
    assert!(stored.get("fallback_providers").is_none(), "a pinned setting the operator never stored stays absent: {stored}");
    assert_eq!(stored["timezone"], json!("UTC"));
}

#[test]
fn remote_configuration_wins_over_the_profile_and_a_local_pin_wins_over_it() {
    let home = home();
    ProfileSettings::update_dotted(home.path(), "redact_secrets", json!(false)).unwrap();
    let origin = "https://fleet.example/feed.json";
    remote_config(home.path(), true, origin, json!({ "redact_secrets": true }));

    let settings = ProfileSettings::load(home.path()).unwrap();
    assert!(settings.redact_secrets, "the remote layer wins over the profile");
    let report_text = serde_json::to_string(&report(home.path()).unwrap()).unwrap();
    assert!(report_text.contains("remote configuration from https://fleet.example"), "{report_text}");
    let refused = format!("{:#}", ProfileSettings::update_dotted(home.path(), "redact_secrets", json!(false)).unwrap_err());
    assert_eq!(refused, "Cannot set 'redact_secrets': it is managed by remote configuration from https://fleet.example and cannot be changed.");

    managed_pins(home.path(), json!({ "redact_secrets": false }));
    assert!(!ProfileSettings::load(home.path()).unwrap().redact_secrets, "the local administrator pin outranks the remote layer");
    assert_eq!(entry(&report(home.path()).unwrap(), "redact_secrets").source, "managed/config.json");

    fs::remove_file(home.path().join(MANAGED_DOCUMENT)).unwrap();
    remote_config(home.path(), false, origin, json!({ "redact_secrets": true }));
    let report = report(home.path()).unwrap();
    assert_eq!((entry(&report, "redact_secrets").value.clone(), entry(&report, "redact_secrets").source.as_str()), (json!(false), "profile"), "a disabled remote layer leaves the operator's setting");
    assert!(!ProfileSettings::load(home.path()).unwrap().redact_secrets);
}

#[test]
fn a_damaged_or_unreadable_layer_is_reported_without_its_values() {
    let home = home();
    write(home.path(), MANAGED_DOCUMENT, r#"{"pins":{"approval_mode":"manual"},"api_key":"fixture-secret-value"#);
    let shown = super::report(home.path()).unwrap();
    assert_eq!(shown.problems, vec!["managed/config.json: ignored, it is not a managed settings document".to_owned()]);
    assert_eq!(Managed::load(home.path()).problems(), shown.problems);
    assert!(!serde_json::to_string(&shown).unwrap().contains("fixture-secret-value"), "a damaged document is never echoed");

    managed_pins(home.path(), json!({ "api_key": "fixture-secret-value" }));
    let shown = super::report(home.path()).unwrap();
    assert_eq!(shown.problems, vec!["managed/config.json: ignored setting 'api_key'".to_owned()]);
    assert!(!serde_json::to_string(&shown).unwrap().contains("fixture-secret-value"));

    managed_pins(home.path(), json!({ "approval_timeout": 0, "settings_version": 9, "no.such.setting": 1, "bad key/secret": 1 }));
    let problems = super::report(home.path()).unwrap().problems;
    assert_eq!(
        problems,
        vec![
            "managed/config.json: ignored setting 'approval_timeout'".to_owned(),
            "managed/config.json: ignored setting 'bad?key?secret'".to_owned(),
            "managed/config.json: ignored setting 'no.such.setting'".to_owned(),
            "managed/config.json: ignored setting 'settings_version'".to_owned(),
        ],
        "only the setting names are reported, never the values"
    );
    assert!(Managed::load(home.path()).layers().is_empty(), "no pin survived validation");

    fs::remove_file(home.path().join(MANAGED_DOCUMENT)).unwrap();
    fs::create_dir_all(home.path().join(MANAGED_DOCUMENT)).unwrap();
    write(home.path(), REMOTE_DOCUMENT, "{\"enabled\":true}");
    let shown = super::report(home.path()).unwrap();
    assert_eq!(shown.problems, vec!["managed/config.json: could not be read".to_owned(), "managed/remote.json: ignored, it is not a remote configuration document".to_owned()]);
}

#[test]
fn a_pin_key_that_could_print_arbitrary_text_is_bounded() {
    let long = "a".repeat(100);
    assert_eq!(shown_key(&long), "a".repeat(64));
    assert_eq!(shown_key("bad key/secret"), "bad?key?secret");
    assert_eq!(shown_key("delegation.roles.ok-name"), "delegation.roles.ok-name");
}

#[test]
fn pin_validation_accepts_only_settable_settings() {
    for (key, value) in [
        ("approval_mode", json!("manual")),
        ("redact_secrets", json!(true)),
        ("delegation.auto_resume", json!(true)),
        ("delegation.roles.reviewer.max_depth", json!(2)),
        ("fallback_providers", json!([{ "provider": "chat", "model": "fixture-model" }])),
    ] {
        assert!(pin_is_valid(key, &value), "{key} is a settable setting");
    }
    for (key, value) in [
        ("approval_mode", json!("sometimes")),
        ("approval_timeout", json!(0)),
        ("no.such.setting", json!(1)),
        ("settings_version", json!(9)),
        ("memory_provider_revision", json!(1)),
        ("delegation.roles.reviewer.max_depth", json!("two")),
        ("delegation..max_depth", json!(2)),
        ("", json!(1)),
        ("mcp_server_settings", json!({ "https://not canonical": {} })),
    ] {
        assert!(!pin_is_valid(key, &value), "{key} is not a settable setting");
    }
}

#[test]
fn a_pin_decides_its_own_key_its_members_and_its_container() {
    assert!(covers("approval_mode", "approval_mode"));
    assert!(covers("approval_mode", "approval_mode.extra"));
    assert!(covers("delegation.max_threads", "delegation"));
    assert!(!covers("approval_mode", "approval_model"));
    assert!(!covers("delegation.max_threads", "delegationx"));
    assert!(!covers("delegation.max_threads", "timezone"));
}

#[test]
fn saving_and_reading_the_remote_layer_reports_a_missing_or_damaged_document() {
    let home = home();
    assert_eq!(load_remote(home.path()).unwrap(), None);
    let config = RemoteConfig {
        enabled: true,
        origin: "https://fleet.example/feed.json".into(),
        pins: BTreeMap::from([("approval_mode".to_owned(), json!("manual"))]),
    };
    save_remote(home.path(), &config).unwrap();
    assert_eq!(load_remote(home.path()).unwrap(), Some(config.clone()));
    assert_eq!(Managed::load(home.path()).layers()[0].source, "remote configuration from https://fleet.example");
    assert_eq!(ProfileSettings::load(home.path()).unwrap().approval_mode, "manual", "the installed layer applies");

    save_remote(home.path(), &RemoteConfig { enabled: false, ..config.clone() }).unwrap();
    assert!(Managed::load(home.path()).layers().is_empty(), "a disabled layer decides nothing");
    assert_eq!(ProfileSettings::load(home.path()).unwrap().approval_mode, "smart");

    write(home.path(), REMOTE_DOCUMENT, "not json");
    assert!(format!("{:#}", load_remote(home.path()).unwrap_err()).contains("Could not read the remote configuration"));
    fs::remove_file(home.path().join(REMOTE_DOCUMENT)).unwrap();
    fs::create_dir_all(home.path().join(REMOTE_DOCUMENT)).unwrap();
    assert!(format!("{:#}", load_remote(home.path()).unwrap_err()).contains("Could not read the remote configuration"));
}

#[cfg(feature = "warlock")]
#[test]
fn a_pinned_warlock_refuses_the_warlock_control() {
    let home = home();
    ProfileSettings::update_warlock(home.path(), |warlock| warlock.use_mcp = true).unwrap();
    assert!(ProfileSettings::load(home.path()).unwrap().warlock.unwrap().use_mcp);

    managed_pins(home.path(), json!({ "warlock.enabled": true }));
    let refused = format!("{:#}", ProfileSettings::update_warlock(home.path(), |warlock| warlock.use_mcp = false).unwrap_err());
    assert_eq!(refused, "Cannot set 'warlock': it is managed by managed/config.json and cannot be changed.");
    assert!(ProfileSettings::load(home.path()).unwrap().warlock.unwrap().use_mcp, "the refused edit changed nothing");
}

#[test]
fn a_pin_under_a_container_the_operator_never_stored_leaves_it_absent() {
    let home = home();
    managed_pins(home.path(), json!({ "warlock.enabled": true }));
    assert!(ProfileSettings::load(home.path()).unwrap().warlock.unwrap().enabled, "the pin applies");
    ProfileSettings::update_dotted(home.path(), "timezone", json!("UTC")).unwrap();
    let stored: Value = serde_json::from_str(&fs::read_to_string(home.path().join("agent-settings.json")).unwrap()).unwrap();
    assert_eq!(stored["warlock"], Value::Null, "the container the pin materialized is not stored: {stored}");
    assert_eq!(stored["timezone"], json!("UTC"));
    fs::remove_file(home.path().join(MANAGED_DOCUMENT)).unwrap();
    let settings = ProfileSettings::load(home.path()).unwrap();
    assert!(settings.warlock.is_none(), "the operator's absent container returns with the pin gone");
    assert_eq!(settings.timezone, "UTC");
}

#[test]
fn a_pin_under_a_missing_optional_container_leaves_the_key_out() {
    let home = home();
    managed_pins(home.path(), json!({ "provider_routing.data_collection": "deny" }));
    assert_eq!(ProfileSettings::load(home.path()).unwrap().provider_routing.unwrap().defaults.data_collection.as_deref(), Some("deny"));
    ProfileSettings::update_dotted(home.path(), "timezone", json!("UTC")).unwrap();
    let stored: Value = serde_json::from_str(&fs::read_to_string(home.path().join("agent-settings.json")).unwrap()).unwrap();
    assert!(stored.get("provider_routing").is_none(), "a skipped container stays out of the file: {stored}");
}

#[test]
fn a_pin_under_an_absent_container_keeps_a_sibling_edit_made_in_the_same_save() {
    let home = home();
    managed_pins(home.path(), json!({ "warlock.enabled": true }));
    ProfileSettings::update_dotted(home.path(), "warlock.use_mcp", json!(true)).unwrap();
    let stored: Value = serde_json::from_str(&fs::read_to_string(home.path().join("agent-settings.json")).unwrap()).unwrap();
    assert_eq!(stored["warlock"]["use_mcp"], json!(true), "the edit inside the container is stored: {stored}");
    assert_eq!(stored["warlock"]["enabled"], json!(false), "the pinned field is not stored as the pin's value");
    assert!(ProfileSettings::load(home.path()).unwrap().warlock.unwrap().enabled, "the pin still decides the effective value");
}

#[test]
fn a_feed_origin_is_named_by_its_http_origin_only() {
    assert_eq!(source_label("https://user:secret@fleet.example/org/key?q=test#token"), "https://fleet.example");
    assert_eq!(source_label("http://127.0.0.1:8080/feed.json?key=secret"), "http://127.0.0.1:8080");
    assert_eq!(source_label("/srv/feeds/fleet.json"), "/srv/feeds/fleet.json", "a local feed keeps its path");
    assert_eq!(source_label("ftp://private.example/feed"), "remote source", "a scheme that is not http keeps no origin");
    assert_eq!(source_label("https://[invalid"), "remote source", "an unparseable origin stays private");
}
