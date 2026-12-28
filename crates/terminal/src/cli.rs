//! Plain terminal commands, with model output isolated on stdout.
use crate::{
    bridge::{self, Command, Event, Ui},
    client,
};
use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use std::{
    io::{self, IsTerminal, Read, Write},
    path::PathBuf,
};

#[derive(Parser, Debug)]
#[command(
    name = "mercury-cli",
    version,
    about = "Mercury agent for your terminal",
    after_help = "Provider settings use MERCURY_BASE_URL, MERCURY_MODEL and MERCURY_API_KEY.\nThe terminal connects to the selected profile's native Mercury gateway."
)]
struct Options {
    /// Configure the profile gateway for a new chat or TUI. See providers for API billing.
    #[arg(long, global = true, requires = "model", conflicts_with = "session")]
    provider: Option<String>,
    /// Model ID for this provider.
    #[arg(long, global = true, requires = "provider")]
    model: Option<String>,
    /// Mercury profile registry directory (defaults to Mercury's data directory).
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,
    /// Existing profile name within the data directory.
    #[arg(long, global = true, default_value = "default")]
    profile: String,
    /// Resume a stored Mercury session.
    #[arg(long, global = true)]
    session: Option<String>,
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand, Debug)]
enum Action {
    /// List terminal provider names and key variables offline.
    Providers,
    /// Send a prompt and stream the response; also accepts piped UTF-8 input.
    Chat {
        /// Prompt text. With no prompt or pipe, open an interactive conversation.
        #[arg(num_args = 0.., allow_hyphen_values = false)]
        prompt: Vec<String>,
    },
    /// List stored sessions for this profile.
    Sessions {
        /// Print the gateway session records as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Review pending approvals and questions in the selected --session.
    Pending {
        #[arg(long)]
        json: bool,
    },
    /// Respond to one reviewed pending prompt, fenced by its execution generation.
    Respond {
        #[arg(long)]
        prompt_id: String,
        #[arg(long)]
        generation: u64,
        /// Approve this one request or deny it, using only a gateway offered choice.
        #[arg(long, value_parser = ["once", "deny"], conflicts_with = "answer", required_unless_present = "answer")]
        choice: Option<String>,
        /// Answer a pending clarification question.
        #[arg(long, conflicts_with = "choice", required_unless_present = "choice")]
        answer: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Read the selected --session and follow its active turn without submitting.
    Follow,
    /// Show whether the profile gateway is running, without starting it.
    Status {
        /// Print structured gateway readiness.
        #[arg(long)]
        json: bool,
    },
    /// Open the full screen Mercury terminal interface.
    Tui,
    /// Print the Mercury terminal version.
    Version,
}

async fn profile_root(options: &Options) -> Result<PathBuf> {
    let base = match &options.data_dir {
        Some(path) => path.clone(),
        None => mercury_gateway::owner::default_dir().await?,
    };
    if options.profile == "default" {
        return Ok(base);
    }
    ensure!(
        mercury_library::profiles::valid_name(&options.profile),
        "Invalid profile name; use lowercase letters, digits, hyphens and underscores"
    );
    let path = base.join("profiles").join(&options.profile);
    ensure!(
        path.is_dir(),
        "Profile '{}' does not exist in {}",
        options.profile,
        base.display()
    );
    Ok(path)
}

pub async fn run() -> Result<()> {
    let options = Options::parse();
    ensure!(
        options.provider.is_none() || matches!(options.command, Action::Chat { .. } | Action::Tui),
        "Provider selection requires a new chat or tui"
    );
    if matches!(options.command, Action::Providers) {
        crate::providers::list();
        return Ok(());
    }
    if matches!(options.command, Action::Version) {
        println!("Mercury CLI {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    let root = profile_root(&options).await?;
    let provider = options
        .provider
        .as_deref()
        .zip(options.model.as_deref())
        .map(|(name, model)| crate::providers::select(&root, name, model))
        .transpose()?;
    match options.command {
        Action::Status { json } => show_status(&root, json).await,
        Action::Sessions { json } => show_sessions(&root, json).await,
        Action::Pending { json } => {
            let session = options
                .session
                .as_deref()
                .context("'pending' requires --session ID")?;
            show_pending(client::pending(&root, session).await?, json)
        }
        Action::Respond {
            prompt_id,
            generation,
            choice,
            answer,
            json,
        } => {
            let session = options
                .session
                .as_deref()
                .context("'respond' requires --session ID")?;
            let response = match (choice, answer) {
                (Some(choice), None) => client::Response::Choice(choice),
                (None, Some(answer)) => client::Response::Answer(answer),
                _ => anyhow::bail!("Choose exactly one of --choice or --answer"),
            };
            let receipt = client::respond(&root, session, &prompt_id, generation, response).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&receipt)?);
            } else {
                println!(
                    "Mercury response acknowledged. Use 'follow --session {}' to read the turn.",
                    clean_line(session)
                );
            }
            Ok(())
        }
        Action::Follow => {
            ensure!(options.session.is_some(), "'follow' requires --session ID");
            let (ui, backend) = bridge::pair(options.profile, options.session.clone());
            let worker = tokio::spawn(client::run(root, options.session, backend, provider));
            finish(worker, follow_session(ui).await).await
        }
        Action::Chat { prompt } => {
            let prompt = read_prompt(prompt)?;
            let (ui, backend) = bridge::pair(options.profile, options.session.clone());
            let worker = tokio::spawn(client::run(root, options.session, backend, provider));
            let result = if let Some(prompt) = prompt {
                chat_once(ui, prompt).await
            } else {
                interactive(ui).await
            };
            finish(worker, result).await
        }
        Action::Tui => {
            ensure!(
                io::stdin().is_terminal() && io::stdout().is_terminal(),
                "The Mercury TUI needs an interactive terminal; use 'chat' with piped input"
            );
            let (ui, backend) = bridge::pair(options.profile, options.session.clone());
            let commands = ui.commands.clone();
            let worker = tokio::spawn(client::run(root, options.session, backend, provider));
            let result = crate::tui::run(ui).await;
            let _ = commands.send(Command::Quit);
            finish(worker, result).await
        }
        Action::Version | Action::Providers => unreachable!("handled before profile lookup"),
    }
}

async fn finish(worker: tokio::task::JoinHandle<Result<()>>, result: Result<()>) -> Result<()> {
    let backend = worker
        .await
        .context("Mercury gateway task stopped unexpectedly")?;
    backend?;
    result
}

fn read_prompt(parts: Vec<String>) -> Result<Option<String>> {
    let mut text = parts.join(" ");
    if !io::stdin().is_terminal() {
        let mut piped = String::new();
        io::stdin()
            .take(mercury_engine::MAX_PROMPT_BYTES as u64 + 1)
            .read_to_string(&mut piped)
            .context("Read UTF-8 prompt from stdin")?;
        ensure!(
            piped.len() <= mercury_engine::MAX_PROMPT_BYTES,
            "Piped prompt exceeds the gateway prompt limit"
        );
        if !piped.is_empty() {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&piped);
        }
        ensure!(
            !text.trim().is_empty(),
            "Pass a prompt or pipe UTF-8 text to 'mercury-cli chat'"
        );
    }
    if text.trim().is_empty() {
        return Ok(None);
    }
    ensure!(
        text.len() <= mercury_engine::MAX_PROMPT_BYTES,
        "Prompt exceeds the gateway prompt limit"
    );
    Ok(Some(text))
}

async fn show_status(root: &std::path::Path, json: bool) -> Result<()> {
    let status = client::status(root).await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&status)?);
    } else {
        println!(
            "Mercury gateway: {}",
            if status["running"] == true {
                "running"
            } else {
                "stopped"
            }
        );
        println!("Profile: {}", terminal_text(&root.display().to_string()));
        if status["running"] == true {
            println!("{}", serde_json::to_string_pretty(&status["gateway"])?);
        }
    }
    Ok(())
}

async fn show_sessions(root: &std::path::Path, json: bool) -> Result<()> {
    let connection = client::Connection::open(root).await?;
    let sessions = connection.sessions().await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&sessions)?);
        return Ok(());
    }
    if sessions.is_empty() {
        println!("No Mercury sessions yet.");
    }
    for session in sessions {
        let id = session["session_id"]
            .as_str()
            .or(session["id"].as_str())
            .unwrap_or("?");
        let title = clean_line(session["title"].as_str().unwrap_or("Untitled"));
        println!("{}\t{title}", clean_line(id));
    }
    Ok(())
}

fn show_pending(pending: serde_json::Value, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(&pending)?);
        return Ok(());
    }
    let mut count = 0;
    for (key, label) in [("approvals", "Approval"), ("questions", "Question")] {
        for request in pending[key].as_array().into_iter().flatten() {
            let id = request["prompt_id"]
                .as_str()
                .or(request["request_id"].as_str())
                .unwrap_or("?");
            println!(
                "{label}: {} (generation {})",
                clean_line(id),
                request["execution_generation"]
            );
            println!("{}", serde_json::to_string_pretty(request)?);
            count += 1;
        }
    }
    if count == 0 {
        println!("No pending Mercury requests.");
    }
    Ok(())
}

fn clean_line(text: &str) -> String {
    text.chars().filter(|ch| !ch.is_control()).collect()
}

/// Keep text harmless when rendered by a terminal, while retaining readable layout.
pub(crate) fn terminal_text(text: &str) -> String {
    text.chars()
        .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
        .collect()
}

async fn chat_once(mut ui: Ui, prompt: String) -> Result<()> {
    ui.commands
        .send(Command::Send(prompt))
        .context("Gateway task is unavailable")?;
    let mut cancel_requested = false;
    let result = loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                if cancel_requested { break Err(anyhow::anyhow!("Detached; resume this session to inspect cancellation")); }
                cancel_requested = true;
                let _ = ui.commands.send(Command::Cancel);
                eprintln!("Mercury: cancelling turn (Ctrl-C again to detach)");
            }
            event = ui.events.recv() => match event {
                Some(Event::Session(id)) => eprintln!("Session: {}", terminal_text(&id)),
                Some(Event::Delta(text)) => write_output(&text)?,
                Some(Event::Error(error)) => break Err(anyhow::anyhow!(error)),
                Some(Event::Done) => {
                    write_output("\n")?;
                    break if cancel_requested { Err(anyhow::anyhow!("Turn cancelled")) } else { Ok(()) };
                }
                Some(Event::Status(_)) | Some(Event::History { .. }) => {}
                Some(Event::Busy(_)) => {}
                Some(Event::Requests(requests)) => {
                    if !requests.is_empty() { break Err(anyhow::anyhow!("A Mercury request needs your response. Review it with 'pending --session ID', then use 'respond' with its prompt ID and generation. The request remains pending.")); }
                }
                None => break Err(anyhow::anyhow!("Gateway connection ended before a complete reply")),
            }
        }
    };
    let _ = ui.commands.send(Command::Quit);
    result
}

fn write_output(text: &str) -> Result<()> {
    let mut output = io::stdout().lock();
    if io::stdout().is_terminal() {
        output.write_all(terminal_text(text).as_bytes())?;
    } else {
        output.write_all(text.as_bytes())?;
    }
    output.flush()?;
    Ok(())
}

async fn follow_session(mut ui: Ui) -> Result<()> {
    let result = loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break Ok(()),
            event = ui.events.recv() => match event {
                Some(Event::Session(id)) => eprintln!("Session: {}", terminal_text(&id)),
                Some(Event::History { user, text }) => write_output(&format!("{}: {}\n", if user { "You" } else { "Mercury" }, text))?,
                Some(Event::Delta(text)) => write_output(&text)?,
                Some(Event::Busy(false)) => break Ok(()),
                Some(Event::Busy(true)) => {}
                Some(Event::Requests(requests)) => {
                    if !requests.is_empty() { break Err(anyhow::anyhow!("This session has a pending Mercury request. Use 'pending --session ID' to review it and 'respond' to answer it.")); }
                }
                Some(Event::Done) => { write_output("\n")?; break Ok(()); }
                Some(Event::Status(status)) => eprintln!("Mercury: {}", terminal_text(&status)),
                Some(Event::Error(error)) => break Err(anyhow::anyhow!(error)),
                None => break Err(anyhow::anyhow!("Gateway connection ended")),
            }
        }
    };
    let _ = ui.commands.send(Command::Quit);
    result
}

async fn interactive(mut ui: Ui) -> Result<()> {
    eprintln!("Mercury — /new starts a session, /cancel stops a turn, /quit exits.");
    let (lines, mut input) = tokio::sync::mpsc::unbounded_channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        loop {
            line.clear();
            if io::stdin()
                .read_line(&mut line)
                .ok()
                .filter(|n| *n > 0)
                .is_none()
            {
                break;
            }
            if lines
                .send(line.trim_end_matches(['\r', '\n']).to_owned())
                .is_err()
            {
                break;
            }
        }
    });
    let mut busy = false;
    eprint!("You: ");
    let result = loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                if busy { let _ = ui.commands.send(Command::Cancel); }
                else { break Ok(()); }
            }
            line = input.recv() => {
                let Some(line) = line else { break Ok(()) };
                match line.as_str() {
                    "/quit" | "/exit" => break Ok(()),
                    "/cancel" => { let _ = ui.commands.send(Command::Cancel); }
                    "/new" => { let _ = ui.commands.send(Command::New); }
                    "" => {}
                    _ if busy => eprintln!("Mercury: wait for the turn or use /cancel"),
                    _ => { busy = true; let _ = ui.commands.send(Command::Send(line)); }
                }
            }
            event = ui.events.recv() => match event {
                Some(Event::Session(id)) => eprintln!("Session: {}", terminal_text(&id)),
                Some(Event::Delta(text)) => write_output(&text)?,
                Some(Event::History { user, text }) => write_output(&format!("{}: {}\n", if user {"You"} else {"Mercury"}, text))?,
                Some(Event::Done) => { busy = false; write_output("\n")?; eprint!("You: "); }
                Some(Event::Error(error)) => { busy = false; eprintln!("Mercury: {}", terminal_text(&error)); eprint!("You: "); }
                Some(Event::Status(_)) => {}
                Some(Event::Busy(active)) => busy = active,
                Some(Event::Requests(requests)) => {
                    for request in requests {
                        eprintln!("Mercury request {} (generation {}): {}", terminal_text(&request.id), request.generation, terminal_text(&request.title));
                        eprintln!("{}", terminal_text(&request.details));
                        eprintln!("Use 'mercury-cli --session ID respond --prompt-id {} --generation {} --choice once|deny' or --answer TEXT.", terminal_text(&request.id), request.generation);
                    }
                }
                None => break Err(anyhow::anyhow!("Gateway connection ended")),
            }
        }
    };
    let _ = ui.commands.send(Command::Quit);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_can_follow_the_command_and_prompt_words_join() {
        let parsed = Options::try_parse_from([
            "mercury-cli",
            "chat",
            "--session",
            "chat-1",
            "hello",
            "Mercury",
        ])
        .unwrap();
        assert_eq!(parsed.session.as_deref(), Some("chat-1"));
        let Action::Chat { prompt } = parsed.command else {
            panic!("chat expected")
        };
        assert_eq!(prompt, ["hello", "Mercury"]);
    }

    #[test]
    fn rejects_unknown_commands_and_missing_flag_values() {
        assert!(Options::try_parse_from(["mercury-cli", "unknown"]).is_err());
        assert!(Options::try_parse_from(["mercury-cli", "--data-dir"]).is_err());
    }

    #[test]
    fn response_requires_one_explicit_choice_or_answer() {
        let prefix = [
            "mercury-cli",
            "respond",
            "--prompt-id",
            "p1",
            "--generation",
            "3",
        ];
        assert!(Options::try_parse_from(prefix).is_err());
        assert!(Options::try_parse_from(prefix.into_iter().chain(["--choice", "once"])).is_ok());
        assert!(
            Options::try_parse_from(prefix.into_iter().chain(["--choice", "permanent"])).is_err()
        );
        assert!(
            Options::try_parse_from(
                prefix
                    .into_iter()
                    .chain(["--choice", "deny", "--answer", "yes"])
            )
            .is_err()
        );
    }

    #[test]
    fn session_titles_do_not_inject_terminal_control_sequences() {
        assert_eq!(clean_line("Hello\n\x1b[2J"), "Hello[2J");
        assert_eq!(terminal_text("a\n\tb\r\x1b[2J\u{009b}"), "a\n\tb[2J");
    }
}
