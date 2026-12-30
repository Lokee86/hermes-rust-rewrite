//! The profile gateway owns discovery, provenance, loading and execution.
//! Reuse its desktop host when this standalone installation has no sibling.
use anyhow::{Context, Result, bail, ensure};
use mercury_gateway::client::GatewayClient;
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

pub fn desktop_host() -> Option<PathBuf> {
    if mercury_engine::environment::var_os("MERCURY_PYTHON_HOST").is_some()
        || mercury_engine::plugins::python_host().is_some()
    {
        return None;
    }
    // Only the standard package locations. Never search cwd or PATH for a host.
    let path = installed_host()?;
    usable_host(&path).then_some(path)
}

// An incomplete Desktop installation can stall in the loader before the
// plugin protocol starts. Don't let it block discovery on every conversation.
fn usable_host(path: &Path) -> bool {
    if !path.is_absolute() || !path.is_file() {
        return false;
    }
    let Ok(mut child) = Command::new(path)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(_) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    false
}

#[cfg(target_os = "macos")]
fn installed_host() -> Option<PathBuf> {
    Some(PathBuf::from(
        "/Applications/Mercury.app/Contents/MacOS/mercury-python-host",
    ))
}
#[cfg(target_os = "linux")]
fn installed_host() -> Option<PathBuf> {
    Some(PathBuf::from("/opt/mercury/bin/mercury-python-host"))
}
#[cfg(windows)]
fn installed_host() -> Option<PathBuf> {
    Some(
        PathBuf::from(std::env::var_os("LOCALAPPDATA")?)
            .join("Programs/Mercury/mercury-python-host.exe"),
    )
}
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn installed_host() -> Option<PathBuf> {
    None
}

fn request(text: &str) -> Result<Option<Value>> {
    match text
        .split_whitespace()
        .skip(1)
        .collect::<Vec<_>>()
        .as_slice()
    {
        [] | ["list"] => Ok(None),
        [action @ ("enable" | "disable"), name] => Ok(Some(
            json!({"action":"toggle","key":name,"enable":*action=="enable"}),
        )),
        _ => bail!("Use /plugins, /plugins enable NAME or /plugins disable NAME"),
    }
}

pub async fn run(client: &GatewayClient, text: &str) -> Result<(Value, Option<String>)> {
    let change = if let Some(params) = request(text)? {
        let reply = client.request("plugins.manage", params).await?;
        ensure!(
            reply["ok"] == true,
            "{}",
            reply["error"]
                .as_str()
                .unwrap_or("Gateway refused the plugin change")
        );
        let name = reply["name"].as_str().context("Missing plugin name")?;
        let enabled = reply["enabled"].as_bool().context("Missing plugin state")?;
        Some(format!(
            "{} {name}",
            if enabled { "Enabled" } else { "Disabled" }
        ))
    } else {
        None
    };
    let installed = client.request("plugins.list", json!({})).await?;
    installed["plugins"]
        .as_array()
        .context("Missing plugin inventory")?;
    Ok((installed, change))
}

pub fn report(installed: &Value, manifest: &Value) -> String {
    let mut lines = vec!["# Profile plugins".to_owned()];
    for plugin in installed["plugins"].as_array().into_iter().flatten() {
        let name = plugin["name"].as_str().unwrap_or("?");
        let state = if plugin["enabled"] == true {
            "enabled"
        } else {
            "disabled"
        };
        let version = plugin["version"].as_str().unwrap_or_default();
        let count = plugin["commands"].as_u64().unwrap_or_default();
        let unit = if count == 1 { "command" } else { "commands" };
        lines.push(format!("{name}  {version}  ·  {state}  ·  {count} {unit}"));
        if let Some(error) = plugin["error"].as_str() {
            lines.push(format!("  {error}"));
        }
    }
    if lines.len() == 1 {
        lines.push("No plugins installed in this profile.".into());
    }
    if let Some(commands) = manifest["plugin_commands"]
        .as_object()
        .filter(|m| !m.is_empty())
    {
        lines.push(String::from("# Plugin commands"));
        for (name, description) in commands {
            lines.push(format!(
                "/{}  {}",
                name.trim_start_matches('/'),
                description.as_str().unwrap_or_default()
            ));
        }
    }
    lines.push(
        "Use /plugins enable NAME or /plugins disable NAME. Changes apply to this profile.".into(),
    );
    crate::cli::terminal_text(&lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn host_probe_requires_an_absolute_executable() {
        assert!(!usable_host(Path::new("mercury-python-host")));
        let dir = tempfile::tempdir().unwrap();
        assert!(!usable_host(dir.path()));
        assert!(!usable_host(&dir.path().join("missing")));
        if let Some(host) = mercury_engine::plugins::python_host() {
            assert!(usable_host(&host));
        }
    }

    #[test]
    fn changes_require_an_explicit_action_and_one_name() {
        for input in ["/plugins", "/plugins list"] {
            assert_eq!(request(input).unwrap(), None);
        }
        for (input, enabled) in [
            ("/plugins enable demo", true),
            ("/plugins disable demo", false),
        ] {
            assert_eq!(
                request(input).unwrap(),
                Some(json!({"action":"toggle","key":"demo","enable":enabled}))
            );
        }
        for input in [
            "/plugins enable",
            "/plugins disable a b",
            "/plugins remove a",
            "/plugins list demo",
        ] {
            assert!(request(input).is_err());
        }
    }
    #[test]
    fn lists_live_commands_and_blocked_plugins_without_control_sequences() {
        let installed = json!({"plugins":[{"name":"one","version":"1","enabled":true,"commands":2},{"name":"two","error":"untrusted\u{1b}"}]});
        let summary = report(
            &installed,
            &json!({"plugin_commands":{"hello":"Say hello"}}),
        );
        for part in [
            "one  1  ·  enabled  ·  2 commands",
            "two",
            "disabled",
            "untrusted",
            "/hello  Say hello",
        ] {
            assert!(summary.contains(part));
        }
        assert!(!summary.contains('\u{1b}'));
        let empty = report(&json!({"plugins":[]}), &Value::Null);
        assert!(empty.contains("No plugins installed"));
        assert!(!empty.contains("Plugin commands"));
    }
}
