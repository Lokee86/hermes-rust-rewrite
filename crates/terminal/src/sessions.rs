//! Resolve and modify conversations through the profile gateway.
use crate::client::Connection;
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

#[derive(clap::Subcommand, Debug)]
pub enum Action {
    /// List stored chats, newest first.
    List(Filter),
    /// Browse chat titles and identifiers.
    Browse(Filter),
    /// Give a session a new title.
    Rename {
        session_id: String,
        #[arg(required=true,num_args=1..)]
        title: Vec<String>,
    },
    /// Export one redacted conversation to a new file or stdout.
    Export {
        output: Option<PathBuf>,
        #[arg(long)]
        session_id: String,
        #[arg(long,default_value="json",value_parser=["json","jsonl","md","html"])]
        format: String,
    },
    /// Archive an existing session without deleting its messages.
    Archive { session_id: String },
    /// Delete a specific session. Requires explicit confirmation.
    Delete {
        session_id: String,
        #[arg(short, long, required = true)]
        yes: bool,
    },
}

#[derive(clap::Args, Debug, Default)]
pub struct Filter {
    #[arg(long)]
    source: Option<String>,
    #[arg(long)]
    limit: Option<usize>,
    #[arg(long)]
    workspace: Option<String>,
    #[arg(long)]
    all: bool,
}

fn id(row: &Value) -> Option<&str> {
    row["session_id"].as_str().or_else(|| row["id"].as_str())
}

fn lookup(rows: &[Value], query: &str) -> Result<String> {
    ensure!(!query.trim().is_empty(), "Enter a title or session ID");
    if rows.iter().any(|r| id(r) == Some(query)) {
        return Ok(query.into());
    }
    let mut matched = rows
        .iter()
        .filter(|r| {
            r["title"].as_str() == Some(query) || id(r).is_some_and(|s| s.starts_with(query))
        })
        .filter_map(id);
    let first = matched
        .next()
        .context("No matching conversation in this profile")?;
    ensure!(
        matched.next().is_none(),
        "Multiple matching conversations. Use a full session ID"
    );
    Ok(first.into())
}

pub async fn resolve(connection: &Connection, query: &str) -> Result<String> {
    if query == "latest" {
        let reply = connection
            .client
            .request("session.most_recent", json!({}))
            .await?;
        return Ok(id(&reply)
            .context("No previous conversations in this profile")?
            .into());
    }
    lookup(&connection.sessions().await?, query)
}

async fn select(connection: &Connection, filter: Filter) -> Result<Vec<Value>> {
    let rows = connection.session_rows(filter.all).await?;
    Ok(filtered(rows, filter))
}

fn filtered(mut rows: Vec<Value>, filter: Filter) -> Vec<Value> {
    rows.retain(|row| {
        filter.source.as_ref().is_none_or(|s| row["source"] == *s)
            && filter.workspace.as_ref().is_none_or(|needle| {
                ["workspace", "cwd", "project_path"]
                    .iter()
                    .any(|key| row[key].as_str().is_some_and(|p| p.contains(needle)))
            })
    });
    rows.truncate(filter.limit.unwrap_or(20));
    rows
}
pub fn titles(rows: &[Value]) -> String {
    if rows.is_empty() {
        return "No Mercury sessions yet.".into();
    }
    rows.iter()
        .map(|row| {
            format!(
                "{}\t{}",
                id(row).unwrap_or("?"),
                row["title"].as_str().unwrap_or("Untitled")
            )
            .chars()
            .filter(|c| !c.is_control() || *c == '\t')
            .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

// Stage beside the destination so the final rename stays on one filesystem.
fn export_directory(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

pub async fn export(
    connection: &Connection,
    sid: &str,
    format: &str,
    output: Option<&Path>,
) -> Result<String> {
    let result = connection
        .client
        .request(
            "session.export",
            json!({"session_id":sid,"format":if format=="html"{"md"}else{format},"redact":true}),
        )
        .await?;
    let text = result["content"]
        .as_str()
        .context("Missing export content")?;
    let html;
    let text = if format == "html" {
        html = html_document(text);
        html.as_str()
    } else {
        text
    };
    let Some(path) = output else {
        return Ok(text.into());
    };
    let mut file = tempfile::NamedTempFile::new_in(export_directory(path))?;
    std::io::Write::write_all(&mut file, text.as_bytes())?;
    file.as_file().sync_all()?;
    file.persist_noclobber(path)
        .context("Could not create export. Choose a new filename")?;
    Ok(format!("Saved {}", path.display()))
}

pub async fn run(root: &Path, action: Option<Action>, json_output: bool) -> Result<()> {
    let connection = Connection::open(root).await?;
    let rpc = &connection.client;
    let result = match action {
        None => Value::Array(connection.sessions().await?),
        Some(Action::List(filter) | Action::Browse(filter)) => {
            Value::Array(select(&connection, filter).await?)
        }
        Some(Action::Delete { session_id, yes }) => {
            ensure!(yes, "Deletion requires --yes");
            rpc.request("session.delete", json!({"session_id":session_id}))
                .await?
        }
        Some(Action::Archive { session_id }) => {
            rpc.request("session.archive", json!({"session_id":session_id}))
                .await?
        }
        Some(Action::Rename { session_id, title }) => {
            let title = title.join(" ");
            ensure!(
                !title.trim().is_empty() && !title.chars().any(char::is_control),
                "Invalid title"
            );
            rpc.request(
                "session.resume",
                json!({"session_id":session_id,"omit_messages":true}),
            )
            .await?;
            rpc.request(
                "slash.exec",
                json!({"session_id":session_id,"command":format!("/title {title}")}),
            )
            .await?
        }
        Some(Action::Export {
            session_id,
            format,
            output,
        }) => {
            let sid = resolve(&connection, &session_id).await?;
            let text = export(&connection, &sid, &format, output.as_deref()).await?;
            output_line!("{}", crate::cli::terminal_text(&text));
            return Ok(());
        }
    };
    if let Some(rows) = result.as_array().filter(|_| !json_output) {
        output_line!("{}", titles(rows));
    } else {
        output_line!("{}", serde_json::to_string_pretty(&result)?);
    }
    Ok(())
}

pub async fn change(
    connection: &Connection,
    current: Option<&str>,
    name: &str,
    args: &str,
) -> Result<String> {
    if name == "/resume" {
        return resolve(connection, args).await;
    }
    let sid = current.context("Start a conversation first")?;
    match name {
        "/branch" | "/fork" => {
            let result=connection.client.request("session.branch_whole",json!({"session_id":sid,"name":args,"idempotency_key":uuid::Uuid::new_v4().to_string()})).await?;
            Ok(id(&result).context("Missing branch identifier")?.into())
        }
        _ => bail!("Invalid session operation"),
    }
}

#[test]
fn ambiguous_titles_and_prefixes_do_not_pick_a_session() {
    let rows = [
        json!({"id":"abc","title":"draft"}),
        json!({"id":"abd","title":"draft"}),
    ];
    assert!(lookup(&rows, "draft").is_err());
    assert!(lookup(&rows, "ab").is_err());
    assert_eq!(lookup(&rows, "abc").unwrap(), "abc");
}

fn html_document(content: &str) -> String {
    let escaped = content
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    format!(
        "<!doctype html><meta charset=\"utf-8\"><title>Mercury conversation</title><pre>{escaped}</pre>"
    )
}

#[test]
fn exports_stage_in_the_destination_directory() {
    assert_eq!(export_directory(Path::new("chat.md")), Path::new("."));
    let folder = Path::new("exports").join("today");
    assert_eq!(export_directory(&folder.join("chat.md")), folder);
}

#[test]
fn export_escapes_untrusted_markup() {
    let page = html_document("</pre><script>x</script>&");
    assert!(!page.contains("<script>"));
    assert!(page.contains("&lt;/pre&gt;&lt;script&gt;x&lt;/script&gt;&amp;"));
}

#[derive(Debug, PartialEq)]
pub enum Prompt {
    Draft(String),
    Retry(String),
}

pub enum Edit {
    Preview(String),
    Applied(Option<Prompt>),
}

pub fn instruction(text: &str) -> Result<Option<String>> {
    let (name, arg) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    let arg = arg.trim();
    Ok(Some(match name {
        "/plan" => {
            ensure!(!arg.is_empty(), "Use /plan <task>");
            format!(
                "Write a markdown implementation plan for the following and save it under .mercury/plans/. Do not execute anything else.\n\n{arg}"
            )
        }
        "/review" => format!(
            "Independently review the work just discussed (code, docs or PR). Report concrete issues, most severe first.\n\n{arg}"
        ),
        "/init" => {
            ensure!(arg.is_empty(), "Use /init without arguments");
            "Scan this project and generate or update AGENTS.md with concise project instructions for agents.".into()
        }
        _ => return Ok(None),
    }))
}

fn turn_prompt(rows: &[Value], index: u64) -> Result<&str> {
    let row = rows
        .iter()
        .find(|row| {
            row["turn_index"] == index && row["role"] == "user" && row["display_kind"] != "hidden"
        })
        .context("The original prompt is unavailable")?;
    ensure!(
        row["attachments"].as_array().is_none_or(Vec::is_empty),
        "Retrying or editing an attached prompt requires the original files"
    );
    let text = row["text"].as_str().context("Missing prompt")?;
    ensure!(
        !text.trim().is_empty() && text.len() <= crate::client::PROMPT_LIMIT,
        "Cannot replay an empty or oversized prompt"
    );
    Ok(text)
}

#[derive(Debug, PartialEq)]
enum Plan {
    Preview(String),
    Rewind(u64, Option<Prompt>),
}

fn plan_edit(rows: &[Value], total: u64, name: &str, arg: &str) -> Result<Plan> {
    if name == "/rewind" && arg.is_empty() {
        let mut list = vec![
            "Use /rewind N to restore prompt N for editing and discard subsequent turns".into(),
        ];
        for row in rows
            .iter()
            .filter(|r| r["role"] == "user" && r["display_kind"] != "hidden")
        {
            if let Some(index) = row["turn_index"].as_u64() {
                let prompt = row["text"]
                    .as_str()
                    .unwrap_or_default()
                    .chars()
                    .take(80)
                    .collect::<String>();
                list.push(format!("{}  {prompt}", index + 1));
            }
        }
        return Ok(Plan::Preview(list.join("\n")));
    }
    let count = if arg.is_empty() {
        1
    } else {
        arg.parse::<u64>().context("Enter a positive turn number")?
    };
    ensure!(
        (1..=total).contains(&count),
        "Choose a turn between 1 and {total}"
    );
    let keep = if name == "/rewind" {
        count - 1
    } else {
        total - count
    };
    let prompt = match name {
        "/undo" => None,
        "/retry" => Some(Prompt::Retry(turn_prompt(rows, keep)?.to_owned())),
        "/rewind" => Some(Prompt::Draft(turn_prompt(rows, keep)?.to_owned())),
        _ => bail!("Unknown history command"),
    };
    Ok(Plan::Rewind(keep, prompt))
}

pub async fn edit(c: &Connection, sid: &str, name: &str, arg: &str) -> Result<Edit> {
    ensure!(
        name != "/retry" || arg.is_empty(),
        "Use /retry without arguments"
    );
    let preview = c
        .client
        .request(
            "session.rewind.preview",
            json!({"session_id":sid,"keep_turns":0}),
        )
        .await?;
    let total = preview["removed_turns"]
        .as_u64()
        .context("Unknown turn count")?;
    let history = c
        .client
        .request("session.history", json!({"session_id":sid}))
        .await?;
    let rows = history["messages"].as_array().context("Invalid history")?;
    let (keep, prompt) = match plan_edit(rows, total, name, arg)? {
        Plan::Preview(text) => return Ok(Edit::Preview(text)),
        Plan::Rewind(keep, prompt) => (keep, prompt),
    };
    c.client.request("session.mutate",json!({
        "session_id":sid,"operation":"rewind","request_id":uuid::Uuid::new_v4().to_string(),
        "expected_revision":preview["revision"],"expected_generation":preview["execution_generation"],
        "expected_authority_epoch":preview["authority_epoch"],"payload":{"keep_turns":keep}
    })).await?;
    Ok(Edit::Applied(prompt))
}

#[test]
fn session_titles_preserve_the_separator_and_strip_terminal_controls() {
    assert_eq!(titles(&[]), "No Mercury sessions yet.");
    let rows = [
        json!({"session_id":"alpha","title":"a\u{1b}\nb"}),
        json!({"session_id":"beta"}),
    ];
    assert_eq!(titles(&rows), "alpha\tab\nbeta\tUntitled");
    assert_eq!(lookup(&rows, "alp").unwrap(), "alpha");
    assert!(lookup(&rows, "missing").is_err());
}

#[test]
fn prompt_replay_refuses_missing_hidden_and_attached_turns() {
    let rows = [
        json!({"role":"user","turn_index":0,"text":"first"}),
        json!({"role":"user","turn_index":1,"attachments":[{}],"text":"second"}),
        json!({"role":"user","turn_index":2,"text":"secret","display_kind":"hidden"}),
    ];
    assert_eq!(turn_prompt(&rows, 0).unwrap(), "first");
    for index in [1, 2, 3] {
        assert!(turn_prompt(&rows, index).is_err())
    }
    assert!(instruction("/plan").is_err());
    assert!(instruction("/init").unwrap().unwrap().contains("AGENTS.md"));
    assert!(
        instruction("/review example")
            .unwrap()
            .unwrap()
            .contains("example")
    );
}

#[test]
fn filtering_applies_both_conditions_before_limiting() {
    let rows = vec![
        json!({"source":"other","workspace":"repo"}),
        json!({"source":"cli","cwd":"elsewhere"}),
        json!({"source":"cli","project_path":"my-repo"}),
        json!({"source":"cli","workspace":"repo"}),
    ];
    let expected = rows[2].clone();
    let filter = Filter {
        source: Some("cli".into()),
        workspace: Some("repo".into()),
        limit: Some(1),
        all: false,
    };
    assert_eq!(filtered(rows, filter), [expected]);
}

#[test]
fn rewind_is_one_based_and_only_lists_visible_prompts() {
    let rows = [
        json!({"role":"assistant","turn_index":0,"text":"answer"}),
        json!({"role":"user","turn_index":0,"display_kind":"hidden","text":"private"}),
        json!({"role":"user","turn_index":0,"text":"first"}),
        json!({"role":"user","turn_index":1,"text":"next"}),
    ];
    let Plan::Preview(text) = plan_edit(&rows, 2, "/rewind", "").unwrap() else {
        panic!()
    };
    assert_eq!(
        text.lines().skip(1).collect::<Vec<_>>(),
        ["1  first", "2  next"]
    );
    assert_eq!(
        plan_edit(&rows, 2, "/rewind", "1").unwrap(),
        Plan::Rewind(0, Some(Prompt::Draft("first".into())))
    );
    assert_eq!(
        plan_edit(&rows, 2, "/retry", "").unwrap(),
        Plan::Rewind(1, Some(Prompt::Retry("next".into())))
    );
    assert_eq!(
        plan_edit(&rows, 2, "/undo", "2").unwrap(),
        Plan::Rewind(0, None)
    );
    assert!(plan_edit(&rows, 2, "/rewind", "3").is_err());
}
