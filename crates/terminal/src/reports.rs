//! Local profile reports for the shell and conversation commands.
use crate::client::Connection;
use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Subcommand};
use serde_json::{Value, json};

#[derive(Args, Debug)]
pub struct Window {
    #[arg(long, default_value_t=30, value_parser=clap::value_parser!(u32).range(1..=3650))]
    days: u32,
    #[arg(long)]
    json: bool,
}

#[derive(Subcommand, Debug)]
pub enum Report {
    /// Count sessions and messages over a time window.
    Insights(Window),
    /// Show activity and available usage bars for this profile.
    Usage(Window),
    /// Inspect the skill curator.
    Curator {
        #[arg(default_value="status",value_parser=["status","pause","resume"])]
        action: String,
        #[arg(long)]
        json: bool,
    },
    /// Print a local diagnostic summary without credentials or log text.
    Debug {
        #[arg(long)]
        json: bool,
    },
    /// Show connectors available to this profile.
    Connectors {
        #[command(subcommand)]
        action: Option<crate::operations::Listing>,
        #[arg(long, global = true)]
        json: bool,
    },
}

impl Report {
    async fn read(&self, c: &Connection) -> Result<(Value, bool)> {
        let (method, params, structured) = match self {
            Self::Insights(w) => ("insights.get", json!({"days":w.days}), w.json),
            Self::Usage(w) => ("usage.bars", json!({"days":w.days}), w.json),
            Self::Curator { action, json } => {
                let method = match action.as_str() {
                    "status" => "skill.curator.status",
                    "pause" => "skill.curator.pause",
                    "resume" => "skill.curator.resume",
                    _ => bail!("Use curator status, pause or resume"),
                };
                (method, json!({}), *json)
            }
            Self::Connectors { json, .. } => ("connectors.list", json!({}), *json),
            Self::Debug { json } => {
                let status = c.client.request("setup.status", json!({})).await?;
                return Ok((
                    json!({"version":env!("CARGO_PKG_VERSION"),"system":std::env::consts::OS,
                    "architecture":std::env::consts::ARCH,"provider_configured":status["provider_configured"]==true,
                    "gateway":"connected"}),
                    *json,
                ));
            }
        };
        Ok((c.client.request(method, params).await?, structured))
    }
    async fn render(&self, c: &Connection) -> Result<String> {
        let (report, structured) = self.read(c).await?;
        if structured || !report.is_object() {
            return Ok(serde_json::to_string_pretty(&report)?);
        }
        let mut lines = Vec::new();
        for (name, value) in report.as_object().context("Invalid report")? {
            let value = if let Some(text) = value.as_str() {
                text.to_owned()
            } else {
                serde_json::to_string_pretty(value)?
            };
            lines.push(format!("{:<20} {}", name.replace('_', " "), value));
        }
        Ok(crate::cli::terminal_text(&lines.join("\n")))
    }
    pub async fn run(&self, root: &std::path::Path) -> Result<()> {
        let connection = Connection::open(root).await?;
        output_line!("{}", self.render(&connection).await?);
        Ok(())
    }
}

pub async fn slash(c: &Connection, line: &str) -> Result<Option<String>> {
    let (cmd, arg) = line.split_once(' ').unwrap_or((line, ""));
    let arg = arg.trim();
    let report = match cmd {
        "/insights" => {
            let days = if arg.is_empty() {
                30
            } else {
                arg.parse::<u32>().context("Usage: /insights [days]")?
            };
            ensure!((1..=3650).contains(&days), "Choose 1 to 3650 days");
            Report::Insights(Window { days, json: false })
        }
        "/debug" => {
            ensure!(
                arg.is_empty(),
                "Only local /debug is supported. No diagnostic was uploaded."
            );
            Report::Debug { json: false }
        }
        "/curator" => Report::Curator {
            action: if arg.is_empty() { "status" } else { arg }.into(),
            json: false,
        },
        "/diff" | "/worktree" => {
            let line = line.to_owned();
            return Ok(Some(
                tokio::task::spawn_blocking(move || {
                    crate::worktree::inspect(&std::env::current_dir()?, &line)
                })
                .await??,
            ));
        }
        _ => return Ok(None),
    };
    Ok(Some(report.render(c).await?))
}
