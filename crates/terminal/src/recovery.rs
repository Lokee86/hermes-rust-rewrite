//! Workspace recovery uses the same preview and confirmation checks as Desktop.
use crate::client::Connection;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

#[derive(Debug, clap::Subcommand)]
pub enum Action {
    /// List available checkpoints.
    List,
    /// Preview a checkpoint by its number or hash.
    Diff { checkpoint: String },
    /// Restore a reviewed checkpoint using its hash and confirmation from diff.
    Restore {
        hash: String,
        #[arg(long)]
        confirmation: String,
    },
}

async fn request(c: &Connection, sid: &str, action: Action) -> Result<Value> {
    let (method, params) = match action {
        Action::List => ("rollback.list", json!({"session_id":sid})),
        Action::Diff { checkpoint } => {
            let hash = if let Ok(number) = checkpoint.parse::<usize>() {
                let index = number
                    .checked_sub(1)
                    .context("Checkpoint numbering starts at 1")?;
                let list = c
                    .client
                    .request("rollback.list", json!({"session_id":sid}))
                    .await?;
                list["checkpoints"][index]["hash"]
                    .as_str()
                    .context("No such checkpoint")?
                    .to_owned()
            } else {
                checkpoint
            };
            let mut reply = c
                .client
                .request("rollback.diff", json!({"session_id":sid,"hash":hash}))
                .await?;
            if let Some(obj) = reply.as_object_mut() {
                obj.insert("hash".into(), json!(hash));
            }
            return Ok(reply);
        }
        Action::Restore { hash, confirmation } => {
            ensure!(!confirmation.is_empty(), "Review a diff before restoring");
            (
                "rollback.restore",
                json!({"session_id":sid,"hash":hash,"confirm":true,"confirmation":confirmation}),
            )
        }
    };
    Ok(c.client.request(method, params).await?)
}

pub async fn shell(
    root: &std::path::Path,
    session: Option<&str>,
    action: Option<Action>,
) -> Result<()> {
    let sid = session.context("Use --session ID with checkpoints")?;
    let connection = Connection::open(root).await?;
    connection
        .client
        .request(
            "session.resume",
            json!({"session_id":sid,"omit_messages":true}),
        )
        .await?;
    let result = request(&connection, sid, action.unwrap_or(Action::List)).await?;
    output_line!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}

pub async fn slash(c: &Connection, sid: Option<&str>, line: &str) -> Result<Option<String>> {
    let result = match line.split_whitespace().next() {
        Some("/diff") if line == "/diff session" => {
            c.client
                .request(
                    "rollback.session_diff",
                    json!({"session_id":sid.context("Start a session first")?}),
                )
                .await?
        }
        Some("/rollback") => {
            request(c, sid.context("Start a session first")?, parse(line)?).await?
        }
        _ => return Ok(None),
    };
    Ok(Some(serde_json::to_string_pretty(&result)?))
}

fn parse(line: &str) -> Result<Action> {
    Ok(
        match line
            .split_whitespace()
            .skip(1)
            .collect::<Vec<_>>()
            .as_slice()
        {
            [] | ["list"] => Action::List,
            [hash] | ["diff", hash] => Action::Diff {
                checkpoint: (*hash).into(),
            },
            ["restore", hash, "--confirm", confirmation] => Action::Restore {
                hash: (*hash).into(),
                confirmation: (*confirmation).into(),
            },
            _ => bail!(
                "Use /rollback [N] or /rollback restore HASH --confirm TOKEN after reviewing the diff"
            ),
        },
    )
}

#[test]
fn rollback_requires_separate_review_and_explicit_confirmation() {
    assert!(matches!(parse("/rollback").unwrap(), Action::List));
    assert!(matches!(parse("/rollback 1").unwrap(), Action::Diff { .. }));
    assert!(parse("/rollback restore 1").is_err());
    assert!(parse("/rollback 1 --all").is_err());
    assert!(matches!(
        parse("/rollback restore abc --confirm reviewed").unwrap(),
        Action::Restore { .. }
    ));
}
