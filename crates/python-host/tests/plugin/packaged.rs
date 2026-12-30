//! Exercise the actual on-disk hosts with their own embedded interpreters.
use super::*;
use std::{env, fs, path::PathBuf};

fn executable(key: &str) -> PathBuf {
    let path = PathBuf::from(env::var_os(key).unwrap_or_else(|| panic!("set {key}")));
    let path = path.canonicalize().unwrap();
    assert!(
        path.is_file(),
        "{key} must name the packaged host executable"
    );
    path
}

fn install(root: &tempfile::TempDir, name: &str, source: &str) -> PathBuf {
    let plugin = root.path().join(name);
    fs::create_dir(&plugin).unwrap();
    fs::write(plugin.join("plugin.yaml"), format!("name: {name}\n")).unwrap();
    fs::write(plugin.join("__init__.py"), source).unwrap();
    plugin
}

fn open(host: &Path, profile: &tempfile::TempDir, reference: &Path) -> Host {
    let mut command = Command::new(host);
    command.env_clear();
    for name in ["PATH", "SYSTEMROOT", "WINDIR"] {
        if let Some(value) = env::var_os(name) {
            command.env(name, value);
        }
    }
    let mut command = fixture_program(command, profile, reference);
    let memory = reference.file_name().unwrap() == "memory";
    fixture_services(&mut command, profile, memory);
    command
        .current_dir(profile.path())
        .env("HOME", profile.path())
        .env("USERPROFILE", profile.path())
        .env("MERCURY_DATA_DIR", profile.path())
        .env("PLUGIN_CONFIG_VOLUME", "loud")
        .env("TMPDIR", profile.path())
        .env("TEMP", profile.path())
        .env("TMP", profile.path());
    Host::spawn(command)
}

fn read_mode(host: &Path, profile: &tempfile::TempDir, fixture: &Path, write: &str) -> Value {
    let mut plugin = open(host, profile, fixture);
    let hello = plugin.request("initialize", json!({"protocolVersion":"2025-06-18"}));
    assert_eq!(hello["result"]["protocolVersion"], "2025-06-18");
    let value = mode(&mut plugin, "main~", write);
    plugin.expect_exit();
    value
}

#[test]
#[ignore = "requires two extracted packages, see the Python host guide"]
fn packaged_upgrade_reload_and_rollback() {
    let previous = executable("MERCURY_PREVIOUS_PLUGIN_HOST");
    let candidate = executable("MERCURY_CANDIDATE_PLUGIN_HOST");
    assert_ne!(previous, candidate, "choose two distinct package locations");
    let profile = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let state = install(&profile, "mode", STATEFUL);
    let other_state = install(&other, "mode", STATEFUL);
    let tool = install(&profile, "shout", PLUGIN);
    let typed = install(&profile, "typed", CONTRIBUTIONS);
    let memory = install(&profile, "memory", COMMAND_AND_MEMORY);
    let incompatible = install(&profile, "unsupported", INCOMPATIBLE);
    assert_eq!(
        read_mode(&previous, &other, &other_state, "independent"),
        "independent"
    );
    assert_eq!(
        read_mode(&previous, &profile, &state, "previous"),
        "previous"
    );
    for (stage, host, expected) in [
        ("reload", &previous, "previous"),
        ("upgrade", &candidate, "previous"),
        ("reload candidate", &candidate, "candidate"),
        ("rollback", &previous, "candidate"),
    ] {
        eprintln!("Checking {stage}");
        assert_eq!(read_mode(host, &profile, &state, ""), expected);
        check_tool_callbacks(open(host, &profile, &tool));
        check_contributions(open(host, &profile, &typed));
        check_refusal(open(host, &profile, &incompatible));
        let trace = profile.path().join("trace");
        if trace.exists() {
            fs::remove_file(trace).unwrap();
        }
        check_memory(&profile, open(host, &profile, &memory));
        if stage == "upgrade" {
            assert_eq!(read_mode(host, &profile, &state, "candidate"), "candidate");
        }
    }
    assert_eq!(
        read_mode(&previous, &other, &other_state, ""),
        "independent"
    );
}
