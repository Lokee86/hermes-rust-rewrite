//! Read the same inventory in shell commands and interactive sessions.
use crate::client::Connection;
use anyhow::{Context, Result};
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, clap::Subcommand)]
pub enum Listing {
    /// List entries in the current profile.
    List,
}

pub fn listing(name: &str) -> Option<(&'static str, &'static str)> {
    match name {
        "skills" => Some(("profiles.describe", "skills")),
        "tools" | "toolsets" => Some(("tools.list", "toolsets")),
        "profile" => Some(("profiles.list", "profiles")),
        "plugins" => Some(("plugins.list", "plugins")),
        "mcp" => Some(("mcp.servers.list", "servers")),
        "memory" => Some(("memory.notes", "entries")),
        _ => None,
    }
}

pub async fn inventory(connection: &Connection, name: &str) -> Result<Value> {
    let (method, field) = listing(name).context("Unknown inventory")?;
    let params = if name == "memory" {
        json!({"action":"list","target":"memory"})
    } else {
        json!({})
    };
    let mut result = connection.client.request(method, params).await?;
    let entries = result
        .get_mut(field)
        .context("Gateway returned an incomplete inventory")?
        .take();
    Ok(entries)
}

pub fn format_rows(entries: &Value) -> Result<String> {
    let rows = entries.as_array().context("Expected a list")?;
    if rows.is_empty() {
        return Ok("No entries.".into());
    }
    let mut lines = Vec::new();
    for entry in rows {
        let label = entry
            .as_str()
            .or_else(|| {
                ["name", "id", "key", "slug"]
                    .iter()
                    .find_map(|key| entry[key].as_str())
            })
            .unwrap_or("•");
        let detail = ["text", "content", "description", "model"]
            .iter()
            .find_map(|key| entry[key].as_str())
            .unwrap_or_default();
        let state = if entry["enabled"] == false {
            " (disabled)"
        } else {
            ""
        };
        lines.push(format!("{label}{state}  {detail}").trim_end().to_owned());
    }
    Ok(lines.join("\n"))
}

pub async fn history(connection: &Connection, id: &str) -> Result<String> {
    let reply = connection
        .client
        .request("session.history", json!({"session_id":id}))
        .await?;
    let rows = reply["messages"].as_array().context("Invalid history")?;
    Ok(transcript(rows))
}

fn transcript(rows: &[Value]) -> String {
    let mut lines = Vec::new();
    for row in rows {
        if row["display_kind"] == "hidden" {
            continue;
        }
        let label = match row["role"].as_str() {
            Some("user") => "You",
            Some("assistant") => "Mercury",
            _ => continue,
        };
        if let Some(text) = row["text"].as_str() {
            lines.push(format!("{label}: {text}"));
        }
    }
    lines.join("\n")
}

fn shell_request(name: &str) -> Option<(&'static str, Value)> {
    match name {
        "doctor" => Some(("setup.status", json!({}))),
        "model" => Some(("setup.runtime_check", json!({}))),
        "config" => Some(("config.show", json!({}))),
        "cron" => Some(("cron.manage", json!({"action":"list"}))),
        _ => None,
    }
}

pub async fn shell(root: &std::path::Path, name: &str, json_output: bool) -> Result<()> {
    let connection = Connection::open(root).await?;
    if let Some((method, params)) = shell_request(name) {
        let result = connection.client.request(method, params).await?;
        if json_output || name == "config" || name == "cron" {
            output_line!("{}", serde_json::to_string_pretty(&result)?);
        } else {
            output_line!(
                "Profile  {}",
                crate::cli::terminal_text(result["profile"].as_str().unwrap_or("default"))
            );
            if name == "doctor" {
                output_line!(
                    "Provider configured  {}",
                    result["provider_configured"] == true
                );
            } else {
                output_line!(
                    "Model  {}",
                    crate::cli::terminal_text(result["model"].as_str().unwrap_or("Unconfigured"))
                );
            }
        }
        return Ok(());
    }
    if name == "commands" {
        let manifest = connection
            .client
            .request("commands.catalog", json!({}))
            .await?;
        let rows = crate::bridge::catalog(&manifest);
        if json_output {
            output_line!("{}", serde_json::to_string_pretty(&rows)?);
        } else {
            for row in rows {
                output_line!("{:22} {}", row.name, row.description);
            }
        }
        return Ok(());
    }
    let entries = inventory(&connection, name).await?;
    if json_output {
        output_line!("{}", serde_json::to_string_pretty(&entries)?);
    } else {
        output_line!("{}", crate::cli::terminal_text(&format_rows(&entries)?));
    }
    Ok(())
}

pub async fn copy_reply(connection: &Connection, id: &str, arg: &str) -> Result<String> {
    let reply = connection
        .client
        .request("session.history", json!({"session_id":id}))
        .await?;
    let rows = reply["messages"].as_array().context("Invalid history")?;
    Ok(crate::display::clipboard(reply_text(rows, arg)?))
}

fn reply_text<'a>(rows: &'a [Value], arg: &str) -> Result<&'a str> {
    let mut replies = rows
        .iter()
        .filter(|r| r["role"] == "assistant" && r["display_kind"] != "hidden")
        .filter_map(|r| r["text"].as_str())
        .filter(|s| !s.is_empty());
    if arg.is_empty() {
        replies.next_back()
    } else {
        let index = arg
            .parse::<usize>()?
            .checked_sub(1)
            .context("Reply numbers start at 1")?;
        replies.nth(index)
    }
    .context("No matching reply")
}

#[test]
fn numbered_replies_ignore_hidden_and_empty_rows() {
    let rows = [
        json!({"role":"user","text":"question"}),
        json!({"role":"assistant","text":"first"}),
        json!({"role":"assistant","text":"last"}),
        json!({"role":"assistant","text":"private","display_kind":"hidden"}),
        json!({"role":"assistant","text":""}),
    ];
    assert_eq!(
        transcript(&rows),
        "You: question\nMercury: first\nMercury: last\nMercury: "
    );
    assert_eq!(reply_text(&rows, "").unwrap(), "last");
    assert_eq!(reply_text(&rows, "1").unwrap(), "first");
    for invalid in ["0", "3", "-1", "last"] {
        assert!(reply_text(&rows, invalid).is_err());
    }
}

#[test]
fn inventory_rows_include_state_and_description() {
    let rows = json!(["first", {"name":"second","enabled":false,"description":"summary"},{"slug":"third","enabled":true}]);
    assert_eq!(
        format_rows(&rows).unwrap(),
        "first\nsecond (disabled)  summary\nthird"
    );
    assert_eq!(format_rows(&json!([])).unwrap(), "No entries.");
    assert!(format_rows(&Value::Null).is_err());
}

#[test]
fn only_cron_requests_a_list_action() {
    assert_eq!(
        shell_request("cron"),
        Some(("cron.manage", json!({"action":"list"})))
    );
    for (name, method) in [
        ("doctor", "setup.status"),
        ("config", "config.show"),
        ("model", "setup.runtime_check"),
    ] {
        assert_eq!(shell_request(name), Some((method, json!({}))));
    }
    assert_eq!(shell_request("unknown"), None);
}
