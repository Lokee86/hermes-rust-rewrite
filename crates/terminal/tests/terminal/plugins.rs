//! End-to-end plugin discovery and invocation through the same host as Desktop.
use super::*;
use mercury_engine::plugins::{CatalogEntry, Installed, PluginProvenance, PluginSource};
use std::fs;

fn install_fixture(root: &Path) -> Result<()> {
    let name = "fixture-command";
    let dir = root.join("plugins").join(name);
    fs::create_dir_all(&dir)?;
    fs::write(
        dir.join("plugin.yaml"),
        "name: fixture-command\nversion: 0.0.1\n",
    )?;
    fs::write(
        dir.join("__init__.py"),
        r#"
def greet(args, *, source=None, session_id=None, session_key=None, platform=None):
    assert session_id and source.chat_id == session_id and platform == "local"
    return "From plugin: " + args

def route(text, **kwargs):
    if text in ("from pipe", "from terminal"):
        return {"create_session": True, "title": "Routed fixture", "reason": "Fixture hook"}

def register(host):
    host.register_hook("pre_prompt_submit", route)
    host.register_command("fixture-greet", greet, description="Local greeting",
                          args_hint="<name>", argument_mode="mixed")
"#,
    )?;
    let generation = "generation-0000000000000000";
    let packages = root
        .join("plugin-data")
        .join(name)
        .join("python-package-generations")
        .join(generation);
    fs::create_dir_all(&packages)?;
    let source = PluginSource::from_catalog(&CatalogEntry {
        repo: "https://example.test/fixtures/plugins".into(),
        sha: "f".repeat(40),
        ..Default::default()
    })?;
    let record = Installed {
        name: name.into(),
        title: "Fixture command".into(),
        version: "0.0.1".into(),
        enabled: true,
        servers: vec!["python".into()],
        sha: source.commit.clone(),
        python_package_generation: Some(generation.into()),
        provenance: Some(PluginProvenance::capture(
            source,
            &dir,
            &[],
            Some(&packages),
        )?),
        ..Default::default()
    };
    fs::write(
        root.join("plugins/installed.json"),
        serde_json::to_vec(&[record])?,
    )?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn profile_plugin_runs_from_the_palette_and_refreshes_after_toggle() -> Result<()> {
    let Some(host) = mercury_engine::plugins::python_host() else {
        eprintln!("Build mercury-python-host or set MERCURY_PYTHON_HOST for the plugin fixture");
        return Ok(());
    };
    let home = tempfile::tempdir()?;
    let root = home.path().to_owned();
    install_fixture(&root)?;
    // No model is listening. The gateway must handle every command locally.
    let result = tokio::task::spawn_blocking(move || {
        exercise_tui(
            &root,
            "http://127.0.0.1:1/v1",
            true,
            false,
            Some(&host),
            &[
                ("❯", "/plugins\r"),
                ("Local greeting", "/fixture-gre"),
                ("Plugin ·", "\tAda\r"),
                ("From plugin: Ada", "/reload plugins\r"),
                (
                    "Plugin commands refreshed",
                    "/plugins disable fixture-command\r",
                ),
                ("disabled  ·  0 commands", "/fixture-greet Ada\r"),
                ("No enabled plugin", "/plugins enable fixture-command\r"),
                ("Enabled fixture-command", "/fixture-greet Lin\r"),
                ("From plugin: Lin", "\x11"),
            ],
        )
    })
    .await;
    stop(home.path()).await?;
    result?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn routed_submissions_follow_the_destination_once() -> Result<()> {
    let Some(host) = mercury_engine::plugins::python_host() else {
        eprintln!("Build mercury-python-host or set MERCURY_PYTHON_HOST for the routing fixture");
        return Ok(());
    };
    let home = tempfile::tempdir()?;
    let root = home.path().to_owned();
    let url = fixture().await?;
    install_fixture(&root)?;
    let result = async {
        let mut cmd = binary(&root, &url);
        cmd.env("MERCURY_PYTHON_HOST", &host).arg("chat");
        let (text, diagnostic) = invoke(&mut cmd, Some("from pipe")).await?;
        ensure!(text.trim() == "Hello pipe", "Misdirected output {text}");
        let ids: Vec<_> = diagnostic
            .lines()
            .filter_map(|s| s.strip_prefix("Session: "))
            .collect();
        ensure!(ids.len() == 2 && ids[0] != ids[1], "{diagnostic}");
        let (continued, _) = invoke(
            binary(&root, &url).args(["--session", ids[1], "chat", "follow up"]),
            None,
        )
        .await?;
        ensure!(continued.trim() == "Hello continued", "{continued}");
        tokio::task::spawn_blocking(move || {
            exercise_tui(
                &root,
                &url,
                false,
                false,
                Some(&host),
                &[
                    ("Type a message", "from terminal\r"),
                    ("Hello terminal", "/status\r"),
                    ("Plugin routed this turn", "\x11"),
                ],
            )
        })
        .await?
    }
    .await;
    stop(home.path()).await?;
    result
}
