#![cfg(feature = "codex-runtime")]

use serde_json::{Value, json};
use std::{fs, process::Command};

#[test]
fn runtime_selection_follows_the_profile_and_local_backend() {
    let profile = tempfile::tempdir().unwrap();
    let root = profile.path().canonicalize().unwrap();
    let cli = |action: &str| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_mercury-gateway"));
        command
            .args(["codex-runtime", action])
            .arg(&root)
            .env_remove("TERMINAL_ENV")
            .current_dir(&root);
        command
    };
    let list = || {
        let result = cli("list").output().unwrap();
        assert!(result.status.success(), "{result:?}");
        serde_json::from_slice::<Value>(&result.stdout).unwrap()
    };
    let config = root.join("codex-runtime.json");
    assert_eq!(list(), json!([]));
    fs::write(
        &config,
        json!({"enabled":true,"project":root,"provider":"fixture","model":"one"}).to_string(),
    )
    .unwrap();
    let enabled = json!([{"runtime":"codex","provider":"fixture","model":"one"}]);
    assert_eq!(list(), enabled);
    let backend = root.join("config.yaml");
    fs::write(&backend, "terminal: {backend: remote}").unwrap();
    assert_eq!(list(), json!([]));
    fs::write(backend, "terminal: {backend: local}").unwrap();
    assert_eq!(list(), enabled);
    fs::write(config, r#"{"enabled":false}"#).unwrap();
    assert_eq!(list(), json!([]));
    // A disabled selection is rejected before reading a prompt or looking up the executable.
    let result = cli("run").arg(root.join("missing")).output().unwrap();
    assert!(!result.status.success() && result.stdout.is_empty());
    assert!(String::from_utf8_lossy(&result.stderr).contains("unavailable for this profile"));
}
