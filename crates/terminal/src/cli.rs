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
    after_help = "Provider settings use MERCURY_BASE_URL, MERCURY_MODEL and MERCURY_API_KEY.\nUse mercury gateway --help for gateway and service commands."
)]
struct Options {
    /// Start with a prompt. Use -Q to exit after the reply.
    #[arg(short = 'q', long, global = true)]
    query: Option<String>,
    /// Send a single prompt and exit.
    #[arg(short='z',long,conflicts_with_all=["query","query_file"])]
    oneshot: Option<String>,
    /// Suppress session diagnostics for scripts.
    #[arg(short = 'Q', long, global = true)]
    quiet: bool,
    /// Read one UTF-8 prompt from a file or use - for stdin.
    #[arg(long, global = true, conflicts_with_all = ["query"])]
    query_file: Option<PathBuf>,
    /// Resume the most recent conversation.
    #[arg(short='c',long="continue",global=true,conflicts_with_all=["session","provider"])]
    latest: bool,
    /// Configure the profile gateway for a new chat. See providers for API billing.
    #[arg(long, global = true, requires = "model", conflicts_with = "session")]
    provider: Option<String>,
    /// Model ID for this provider.
    #[arg(short = 'm', long, global = true, conflicts_with_all=["session","latest"])]
    model: Option<String>,
    /// Mercury profile registry directory (defaults to Mercury's data directory).
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,
    /// Existing profile name within the data directory.
    #[arg(short = 'p', long, global = true, default_value = "default")]
    profile: String,
    /// Resume a stored Mercury session.
    #[arg(short = 'r', long, visible_alias = "resume", global = true)]
    session: Option<String>,
    #[command(subcommand)]
    command: Option<Action>,
}

#[derive(Subcommand, Debug)]
enum Action {
    /// Generate completions for bash, zsh or fish.
    Completion {
        #[arg(default_value="bash",value_parser=["bash","zsh","fish"])]
        shell: String,
    },
    /// Inspect a workspace checkpoint or restore a reviewed diff.
    Checkpoints {
        #[command(subcommand)]
        action: Option<crate::recovery::Action>,
    },
    /// Start and manage the native gateway. Put gateway before its options.
    #[command(disable_help_flag = true)]
    Gateway {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    #[command(flatten)]
    Report(crate::reports::Report),
    /// Resume a conversation by ID, title or prefix. Defaults to the latest.
    Resume {
        #[arg(default_value = "latest")]
        target: String,
    },
    /// Audit Git worktrees and preview cleanup.
    Worktree(crate::worktree::WorktreeArgs),
    /// Choose how Mercury opens and set a provider for new chats.
    Setup,
    /// Update the CLI from the installation channel.
    Update {
        /// Follow main for source installations.
        #[arg(long, alias = "preview")]
        main: bool,
    },
    /// List terminal provider names and key variables offline.
    Providers,
    /// Send a prompt and stream the response; also accepts piped UTF-8 input.
    #[command(visible_alias = "cli")]
    Chat {
        /// Exit after the first reply, including in an interactive terminal.
        #[arg(long = "oneshot")]
        once: bool,
        /// Prompt text. With no prompt or pipe, open an interactive conversation.
        #[arg(num_args = 0.., allow_hyphen_values = false)]
        prompt: Vec<String>,
    },
    /// List stored sessions for this profile.
    Sessions {
        #[command(subcommand)]
        action: Option<crate::sessions::Action>,
        /// Print the gateway session records as JSON.
        #[arg(long, global = true)]
        json: bool,
    },
    #[command(flatten)]
    Inventory(Inventory),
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

fn licenses() -> Result<()> {
    output_line!(
        "{}\n{}\n{}",
        include_str!("../../../LICENSE"),
        include_str!("../../../LICENSE-UPSTREAM-AGENT"),
        include_str!("../../../RELIQUARY-NOTICE")
    );
    Ok(())
}

pub async fn run() -> Result<()> {
    if std::env::args_os()
        .nth(1)
        .is_some_and(|v| v == "--licenses")
    {
        return licenses();
    }
    let mut options = Options::parse();

    if options.oneshot.is_some() {
        options.query = options.oneshot.take();
        options.quiet = true;
    }
    let explicit = options.query.is_some() || options.query_file.is_some();
    if options.model.is_some() && options.provider.is_none() {
        options.provider = Some("configured".into());
    }
    normalize(&mut options)?;
    ensure!(
        options.provider.is_none() || matches!(options.command, None | Some(Action::Chat { .. })),
        "Provider selection requires a new chat"
    );
    match &options.command {
        Some(Action::Update { main }) => return crate::launcher::update(*main),
        Some(Action::Providers) => {
            crate::providers::list()?;
            return Ok(());
        }
        Some(Action::Completion { shell }) => {
            use clap::CommandFactory;
            let mut command = Options::command();
            command.build();
            output_line!("{}", crate::shell_completion::render(&command, shell));
            return Ok(());
        }
        Some(Action::Version) => {
            output_line!("Mercury CLI {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        _ => {}
    }
    let root = profile_root(&options).await?;
    if options.latest {
        options.session = Some("latest".into());
    }
    if matches!(options.command, Some(Action::Setup)) {
        return setup_profile(&root, &options.profile).await;
    }
    launch(options, root, explicit).await
}

fn setup_needs_child(root: &std::path::Path, data_dir: Option<&std::ffi::OsStr>) -> bool {
    data_dir != Some(root.as_os_str())
}

/// Device sign-in and token refresh use the process profile, just like a gateway owner.
/// Scope that environment to a child rather than changing it on a live Tokio runtime.
async fn setup_profile(root: &std::path::Path, profile: &str) -> Result<()> {
    if setup_needs_child(root, std::env::var_os("MERCURY_DATA_DIR").as_deref()) {
        let base = if profile == "default" {
            root
        } else {
            root.parent()
                .and_then(std::path::Path::parent)
                .context("Invalid profile directory")?
        };
        let status = std::process::Command::new(std::env::current_exe()?)
            .env("MERCURY_DATA_DIR", root)
            .arg("--data-dir")
            .arg(base)
            .arg("--profile")
            .arg(profile)
            .arg("setup")
            .status()?;
        ensure!(status.success(), "Setup did not finish");
        return Ok(());
    }
    crate::setup::run(root, &clean_line(profile)).await
}

fn resolve_launch(
    options: &mut Options,
    root: &std::path::Path,
) -> Result<(Action, Option<crate::providers::Route>)> {
    let defaults = if matches!(options.command, None | Some(Action::Chat { .. }))
        && options.provider.is_none()
    {
        crate::setup::Preferences::read(root)?
    } else {
        Default::default()
    };
    let command = options.command.take().unwrap_or(Action::Chat {
        prompt: Vec::new(),
        once: false,
    });
    let provider = options
        .provider
        .take()
        .zip(options.model.take())
        .or(defaults.route.filter(|_| options.session.is_none()))
        .map(|(name, model)| crate::providers::select(root, &name, &model))
        .transpose()?;
    Ok((command, provider))
}

fn seed_chat(explicit: bool, once: bool, quiet: bool, input_tty: bool, output_tty: bool) -> bool {
    explicit && !once && !quiet && input_tty && output_tty
}

async fn launch_chat(
    options: Options,
    root: PathBuf,
    provider: Option<crate::providers::Route>,
    explicit: bool,
    prompt: Vec<String>,
    once: bool,
) -> Result<()> {
    let prompt = read_prompt(prompt, explicit)?;
    ensure!(
        !once || prompt.is_some(),
        "chat --oneshot requires a prompt"
    );
    let seeded = seed_chat(
        explicit,
        once,
        options.quiet,
        io::stdin().is_terminal(),
        io::stdout().is_terminal(),
    );
    let (ui, mut backend) = bridge::pair(options.profile, options.session.clone());
    backend.interactive = seeded || prompt.is_none();
    let worker = tokio::spawn(client::run(root, options.session, backend, provider));
    let result = if seeded {
        interactive(ui, prompt).await
    } else if let Some(prompt) = prompt {
        chat_once(ui, prompt, options.quiet).await
    } else {
        interactive(ui, None).await
    };
    finish(worker, result).await
}

async fn launch(mut options: Options, root: PathBuf, explicit: bool) -> Result<()> {
    let (command, provider) = resolve_launch(&mut options, &root)?;
    match command {
        Action::Resume { .. } => unreachable!("normalized into chat"),
        Action::Report(report) => report.run(&root).await,
        Action::Gateway { .. } => anyhow::bail!("Use mercury gateway followed by gateway options"),
        Action::Checkpoints { action } => {
            crate::recovery::shell(&root, options.session.as_deref(), action).await
        }
        Action::Worktree(args) => crate::worktree::run(args),
        Action::Status { json } => show_status(&root, json).await,
        Action::Sessions { json, action } => crate::sessions::run(&root, action, json).await,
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
                output_line!("{}", serde_json::to_string_pretty(&receipt)?);
            } else {
                output_line!(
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
        Action::Chat { prompt, once } => {
            launch_chat(options, root, provider, explicit, prompt, once).await
        }
        Action::Inventory(inventory) => {
            let (name, json) = inventory_args(&inventory);
            crate::operations::shell(&root, name, json).await
        }
        Action::Completion { .. }
        | Action::Setup
        | Action::Update { .. }
        | Action::Version
        | Action::Providers => {
            unreachable!("handled before profile lookup")
        }
    }
}

#[derive(Subcommand, Debug)]
enum Inventory {
    /// List installed skills.
    Skills {
        #[command(subcommand)]
        action: Option<crate::operations::Listing>,
        #[arg(long, global = true)]
        json: bool,
    },
    /// List available toolsets.
    Tools {
        #[command(subcommand)]
        action: Option<crate::operations::Listing>,
        #[arg(long, global = true)]
        json: bool,
    },
    /// List profiles.
    Profile {
        #[command(subcommand)]
        action: Option<crate::operations::Listing>,
        #[arg(long, global = true)]
        json: bool,
    },
    /// List installed plugins.
    Plugins {
        #[command(subcommand)]
        action: Option<crate::operations::Listing>,
        #[arg(long, global = true)]
        json: bool,
    },
    /// List MCP servers.
    Mcp {
        #[command(subcommand)]
        action: Option<crate::operations::Listing>,
        #[arg(long, global = true)]
        json: bool,
    },
    /// List profile memory notes.
    Memory {
        #[command(subcommand)]
        action: Option<crate::operations::Listing>,
        #[arg(long, global = true)]
        json: bool,
    },
    /// Check profile and provider readiness without sending a message.
    Doctor {
        #[arg(long)]
        json: bool,
    },
    /// Show the active gateway model and profile.
    Model {
        #[arg(long)]
        json: bool,
    },
    /// Read the gateway's safe configuration summary.
    Config {
        #[command(subcommand)]
        action: Option<Show>,
        #[arg(long, global = true)]
        json: bool,
    },
    /// List scheduled jobs for the current profile.
    Cron {
        #[command(subcommand)]
        action: Option<crate::operations::Listing>,
        #[arg(long, global = true)]
        json: bool,
    },
    /// Discover native commands and plugin aliases.
    Commands {
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
enum Show {
    Show,
}

fn inventory_args(command: &Inventory) -> (&'static str, bool) {
    match command {
        Inventory::Skills { json, .. } => ("skills", *json),
        Inventory::Tools { json, .. } => ("tools", *json),
        Inventory::Profile { json, .. } => ("profile", *json),
        Inventory::Plugins { json, .. } => ("plugins", *json),
        Inventory::Mcp { json, .. } => ("mcp", *json),
        Inventory::Memory { json, .. } => ("memory", *json),
        Inventory::Doctor { json } => ("doctor", *json),
        Inventory::Model { json } => ("model", *json),
        Inventory::Config { json, .. } => ("config", *json),
        Inventory::Cron { json, .. } => ("cron", *json),
        Inventory::Commands { json } => ("commands", *json),
    }
}

async fn finish(worker: tokio::task::JoinHandle<Result<()>>, result: Result<()>) -> Result<()> {
    let backend = worker
        .await
        .context("Mercury gateway task stopped unexpectedly")?;
    backend?;
    result
}

fn read_prompt(parts: Vec<String>, explicit: bool) -> Result<Option<String>> {
    let mut text = parts.join(" ");
    if !explicit && !io::stdin().is_terminal() {
        let piped = read_bounded(io::stdin()).context("Read UTF-8 prompt from stdin")?;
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
        text.len() <= client::PROMPT_LIMIT,
        "Prompt exceeds the gateway prompt limit"
    );
    Ok(Some(text))
}

async fn show_status(root: &std::path::Path, json: bool) -> Result<()> {
    let status = client::status(root).await?;
    if json {
        output_line!("{}", serde_json::to_string_pretty(&status)?);
    } else {
        output_line!(
            "Mercury gateway: {}",
            if status["running"] == true {
                "running"
            } else {
                "stopped"
            }
        );
        output_line!("Profile: {}", terminal_text(&root.display().to_string()));
        if status["running"] == true {
            output_line!("{}", serde_json::to_string_pretty(&status["gateway"])?);
        }
    }
    Ok(())
}

fn show_pending(pending: serde_json::Value, json: bool) -> Result<()> {
    if json {
        output_line!("{}", serde_json::to_string_pretty(&pending)?);
        return Ok(());
    }
    let mut found = false;
    for (key, label) in [("approvals", "Approval"), ("questions", "Question")] {
        for request in pending[key].as_array().into_iter().flatten() {
            let id = request["prompt_id"]
                .as_str()
                .or(request["request_id"].as_str())
                .unwrap_or("?");
            output_line!(
                "{label}: {} (generation {})",
                clean_line(id),
                request["execution_generation"]
            );
            output_line!("{}", serde_json::to_string_pretty(request)?);
            found = true;
        }
    }
    if !found {
        output_line!("No pending Mercury requests.");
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

async fn chat_once(mut ui: Ui, prompt: String, quiet: bool) -> Result<()> {
    ui.commands
        .send(Command::Send(prompt))
        .context("Gateway task is unavailable")?;
    let mut cancel_requested = false;
    // A reply that ends without a newline must not swallow the error or notice
    // that follows it on the same terminal row.
    let mut open = false;
    let result = loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                if cancel_requested {
                    break Err(anyhow::anyhow!("Detached; resume this session to inspect cancellation"));
                }
                cancel_requested = true;
                let _ = ui.commands.send(Command::Cancel);
                eprintln!("Mercury: cancelling turn (Ctrl-C again to detach)");
            }
            event = ui.events.recv() => {
                let Some(first) = event else {
                    break Err(anyhow::anyhow!("Gateway connection ended before a complete reply"));
                };
                let mut queued = vec![first];
                while queued.len() < 64 {
                    match ui.events.try_recv() {
                        Ok(event) => queued.push(event),
                        Err(_) => break,
                    }
                }
                let mut finished = None;
                for event in merge(queued) {
                    match event {
                        Event::Draft(_) | Event::Intro(_) | Event::Notice(_) | Event::Reset | Event::Commands(_) => {}
                        Event::Session(id) => if !quiet { eprintln!("Session: {}", terminal_text(&id)); },
                        Event::Delta(text) => {
                            write_output(&text)?;
                            open = !text.ends_with('\n');
                        }
                        Event::Error(error) => {
                            if open {
                                write_output("\n")?;
                            }
                            finished = Some(Err(anyhow::anyhow!(error)));
                            break;
                        }
                        Event::Done => {
                            write_output("\n")?;
                            finished = Some(if cancel_requested {
                                Err(anyhow::anyhow!("Turn cancelled"))
                            } else {
                                Ok(())
                            });
                            break;
                        }
                        Event::Status(_) | Event::Busy(_) => {}
                        Event::History(_) => {}
                        Event::Requests(requests) => {
                            if !requests.is_empty() {
                                if open {
                                    write_output("\n")?;
                                }
                                finished = Some(Err(anyhow::anyhow!("A Mercury request needs your response. Review it with 'pending --session ID', then use 'respond' with its prompt ID and generation. The request remains pending.")));
                                break;
                            }
                        }
                    }
                }
                if let Some(result) = finished {
                    break result;
                }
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
    let mut open = false;
    let result = loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break Ok(()),
            event = ui.events.recv() => {
                let Some(first) = event else {
                    break Err(anyhow::anyhow!("Gateway connection ended"));
                };
                let mut queued = vec![first];
                while queued.len() < 64 {
                    match ui.events.try_recv() {
                        Ok(event) => queued.push(event),
                        Err(_) => break,
                    }
                }
                let mut finished = None;
                for event in merge(queued) {
                    match event {
                        Event::Draft(_) | Event::Intro(_) | Event::Notice(_) | Event::Reset | Event::Commands(_) => {}
                        Event::Session(id) => eprintln!("Session: {}", terminal_text(&id)),
                        Event::History(text) | Event::Delta(text) => {
                            open = !text.ends_with('\n');
                            write_output(&text)?;
                        }
                        Event::Busy(true) => {}
                        Event::Busy(false) => {
                            finished = Some(Ok(()));
                            break;
                        }
                        Event::Requests(requests) => {
                            if !requests.is_empty() {
                                if open {
                                    write_output("\n")?;
                                }
                                finished = Some(Err(anyhow::anyhow!("This session has a pending Mercury request. Use 'pending --session ID' to review it and 'respond' to answer it.")));
                                break;
                            }
                        }
                        Event::Done => {
                            write_output("\n")?;
                            finished = Some(Ok(()));
                            break;
                        }
                        Event::Status(status) => eprintln!("Mercury: {}", terminal_text(&status)),
                        Event::Error(error) => {
                            if open {
                                write_output("\n")?;
                            }
                            finished = Some(Err(anyhow::anyhow!(error)));
                            break;
                        }
                    }
                }
                if let Some(result) = finished {
                    break result;
                }
            }
        }
    };
    let _ = ui.commands.send(Command::Quit);
    result
}

async fn interactive(mut ui: Ui, seed: Option<String>) -> Result<()> {
    ensure!(
        io::stdout().is_terminal(),
        "Use -q or a piped prompt when redirecting output"
    );
    let mut startup = Vec::new();
    let info = tokio::time::timeout(std::time::Duration::from_millis(2400), async {
        let _ = ui.commands.send(Command::Intro);
        while let Some(event) = ui.events.recv().await {
            if let Event::Intro(info) = event {
                return info;
            }
            startup.push(event);
        }
        Default::default()
    })
    .await
    .unwrap_or_default();
    crate::line_input::context(&info.model, &ui.profile);
    crate::banner::print(
        &info,
        &clean_line(&ui.profile),
        ui.session.as_deref().map(clean_line).as_deref(),
    );
    let (lines, mut input) = tokio::sync::mpsc::unbounded_channel();
    let reader = tokio::spawn(crate::line_input::read(lines));
    let _ = ui.commands.send(Command::Discover);
    let result = conversation(&mut ui, &mut input, startup, seed).await;
    drop(input);
    let _ = ui.commands.send(Command::Quit);
    reader
        .await
        .context("Terminal input stopped unexpectedly")??;
    if result? {
        crate::launcher::update(false)?;
    }
    Ok(())
}

async fn conversation(
    ui: &mut Ui,
    input: &mut tokio::sync::mpsc::UnboundedReceiver<String>,
    startup: Vec<Event>,
    seed: Option<String>,
) -> Result<bool> {
    let mut busy = false;
    for event in startup {
        display_event(ui, &mut busy, event)?;
    }
    if let Some(text) = seed {
        ensure!(!busy, "Cannot seed a conversation with an active turn");
        crate::line_input::write(&format!("❯ {}\n☿ Mercury › ", terminal_text(&text)))?;
        busy = true;
        ui.commands
            .send(Command::Send(text))
            .context("Gateway disconnected")?;
    }
    loop {
        tokio::select! {
            line=input.recv()=>{
                let Some(line)=line else {return Ok(false)};
                if line.trim()=="/update" && !busy{return Ok(true)}
                if handle_line(ui,&mut busy,line)? {return Ok(false)}
            }
            _=tokio::signal::ctrl_c()=>{
                if handle_line(ui,&mut busy,"\u{3}".into())? {return Ok(false)}
            }
            event=ui.events.recv()=>{
                let first=event.context("Gateway connection ended")?;
                for event in batch(ui,first) {
                    display_event(ui,&mut busy,event)?;
                }
            }
        }
    }
}

fn handle_line(ui: &mut Ui, busy: &mut bool, line: String) -> Result<bool> {
    use crate::line_input::write;
    match line.trim() {
        "/session" | "/status" => write(&format!(
            "{}\n",
            ui.session
                .as_deref()
                .map(clean_line)
                .unwrap_or_else(|| "New conversation".into())
        ))?,
        "/quit" | "/exit" => return Ok(true),
        "\u{3}" if !*busy => return Ok(true),
        "/cancel" | "/stop" | "\u{3}" => {
            if *busy {
                let _ = ui.commands.send(Command::Cancel);
            }
        }
        "/clear" | "/new" | "/reset" if !*busy => {
            if line.trim() == "/clear" {
                crate::line_input::clear()?;
            }
            ui.session = None;
            let _ = ui.commands.send(Command::New);
            let _ = ui.commands.send(Command::Discover);
            write("New conversation\n")?;
        }
        _ => route_input(ui, busy, line)?,
    }
    Ok(false)
}

fn route_input(ui: &mut Ui, busy: &mut bool, line: String) -> Result<()> {
    use crate::line_input::write;
    match line.trim() {
        "" => {}
        text if text.starts_with('/') && crate::line_input::command(text)? => {}
        text if *busy && bridge::during_turn(text) => {
            let _ = ui.commands.send(Command::interactive(line));
        }
        _ if *busy => write("Wait for the turn or use /cancel\n")?,
        _ => {
            *busy = true;
            if !line.trim_start().starts_with('/') {
                write("☿ Mercury › ")?;
            }
            let _ = ui.commands.send(Command::interactive(line));
        }
    }
    Ok(())
}

/// Drain everything already queued and merge adjacent streamed chunks: one
/// screen update renders a whole burst instead of one redraw per token.
fn batch(ui: &mut Ui, first: Event) -> Vec<Event> {
    let mut events = vec![first];
    while events.len() < 64 {
        match ui.events.try_recv() {
            Ok(event) => events.push(event),
            Err(_) => break,
        }
    }
    merge(events)
}

fn merge(events: Vec<Event>) -> Vec<Event> {
    let mut merged: Vec<Event> = Vec::with_capacity(events.len());
    for event in events {
        match (merged.last_mut(), event) {
            (Some(Event::Delta(previous)), Event::Delta(next)) => previous.push_str(&next),
            (_, event) => merged.push(event),
        }
    }
    merged
}

fn display_event(ui: &mut Ui, busy: &mut bool, event: Event) -> Result<()> {
    use crate::line_input::write;
    match event {
        Event::Intro(data) => crate::line_input::context(&data.model, &ui.profile),
        Event::Reset => {
            ui.session = None;
            crate::line_input::clear()?;
        }
        Event::Commands(rows) => crate::line_input::set_commands(rows),
        Event::Session(id) => {
            ui.session = Some(id);
            let _ = ui.commands.send(Command::Discover);
        }
        Event::History(text) | Event::Delta(text) => write(&terminal_text(&text))?,
        Event::Done => {
            *busy = false;
            write("\n")?;
            crate::line_input::status("Ready")?;
        }
        Event::Error(error) => {
            *busy = false;
            crate::line_input::status("Error")?;
            crate::line_input::ensure_line()?;
            write(&format!("Mercury: {}\n", terminal_text(&error)))?;
        }
        Event::Draft(text) => crate::line_input::draft(&text)?,
        Event::Notice(text) => write(&format!("\n{}\n", terminal_text(&text)))?,
        Event::Status(status) => crate::line_input::status(&status)?,
        Event::Busy(active) => *busy = active,
        Event::Requests(requests) => display_requests(requests)?,
    }
    Ok(())
}

pub(crate) fn display_requests(requests: Vec<bridge::PendingRequest>) -> Result<()> {
    use crate::bridge::RequestKind;
    use crate::line_input::write;
    if !requests.is_empty() {
        crate::line_input::ensure_line()?;
    }
    for request in requests {
        write(&format!(
            "{}\n{}\n",
            terminal_text(&request.title),
            terminal_text(&request.details)
        ))?;
        let suffix = match request.kind {
            RequestKind::Approval {
                allow_once: true,
                allow_deny: true,
            } => "--choice once or --choice deny",
            RequestKind::Approval {
                allow_once: true, ..
            } => "--choice once",
            RequestKind::Approval {
                allow_deny: true, ..
            } => "--choice deny",
            RequestKind::Approval { .. } => continue,
            RequestKind::Clarification => "--answer TEXT",
        };
        write(&format!(
            "Use 'mercury-cli --session ID respond --prompt-id {} --generation {}' with {suffix}.\n",
            clean_line(&request.id),
            request.generation
        ))?;
    }
    Ok(())
}

fn normalize(options: &mut Options) -> Result<()> {
    if let Some(Action::Resume { target }) = &options.command {
        ensure!(
            options.session.is_none() && !options.latest && options.model.is_none(),
            "Use one session selector and keep its model"
        );
        options.session = Some(target.clone());
        options.command = None;
    }
    if options.query.is_some() || options.query_file.is_some() {
        ensure!(
            match &options.command {
                None => true,
                Some(Action::Chat { prompt, .. }) => prompt.is_empty(),
                _ => false,
            },
            "Use -q or --query-file by itself or with chat and no positional prompt"
        );
        let query = match options.query_file.take() {
            Some(path) => read_query(&path)?,
            None => options.query.take().context("Missing query")?,
        };
        ensure!(!query.trim().is_empty(), "Enter a query");
        options.command = Some(Action::Chat {
            once: matches!(&options.command, Some(Action::Chat { once: true, .. })),
            prompt: vec![query],
        });
    }
    if options.latest || options.session.as_deref() == Some("latest") {
        ensure!(
            matches!(
                options.command,
                None | Some(Action::Chat { .. } | Action::Follow)
            ),
            "Use a specific session ID for this command"
        );
    }
    Ok(())
}

fn read_query(path: &std::path::Path) -> Result<String> {
    let reader: Box<dyn Read> = if path == std::path::Path::new("-") {
        Box::new(io::stdin())
    } else {
        Box::new(std::fs::File::open(path).context("Open query file")?)
    };
    read_bounded(reader)
}

fn read_bounded(reader: impl Read) -> Result<String> {
    let mut query = String::new();
    reader
        .take(client::PROMPT_LIMIT as u64 + 1)
        .read_to_string(&mut query)
        .context("Read UTF-8 query")?;
    ensure!(
        query.len() <= client::PROMPT_LIMIT,
        "Query exceeds the gateway prompt limit"
    );
    Ok(query)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_explicit_interactive_prompts_seed_a_chat() {
        assert!(seed_chat(true, false, false, true, true));
        assert!(!seed_chat(false, false, false, true, true));
        assert!(!seed_chat(true, true, false, true, true));
        assert!(!seed_chat(true, false, true, true, true));
        assert!(!seed_chat(true, false, false, false, true));
        assert!(!seed_chat(true, false, false, true, false));
        let limit = "a".repeat(client::PROMPT_LIMIT);
        assert_eq!(read_bounded(limit.as_bytes()).unwrap(), limit);
        assert!(read_bounded((limit + "a").as_bytes()).is_err());
    }

    #[test]
    fn busy_chat_accepts_only_live_controls_and_defers_reset() {
        let (mut ui, mut back) = bridge::pair("default".into(), Some("chat".into()));
        let mut busy = true;
        handle_line(&mut ui, &mut busy, "/status".into()).unwrap();
        assert!(back.commands.try_recv().is_err());
        for text in ["/stop", "/cancel", "\u{3}"] {
            assert!(!handle_line(&mut ui, &mut busy, text.into()).unwrap());
            assert_eq!(back.commands.try_recv().unwrap(), Command::Cancel);
        }
        for text in ["/new", "wait"] {
            assert!(!handle_line(&mut ui, &mut busy, text.into()).unwrap());
            assert!(back.commands.try_recv().is_err());
        }
        assert_eq!(ui.session.as_deref(), Some("chat"));
        handle_line(&mut ui, &mut busy, "/btw ask".into()).unwrap();
        assert_eq!(
            back.commands.try_recv().unwrap(),
            Command::Slash("/btw ask".into())
        );
        busy = false;
        for text in ["/session", "/redraw"] {
            assert!(!handle_line(&mut ui, &mut busy, text.into()).unwrap());
            assert!(!busy);
            assert!(back.commands.try_recv().is_err());
        }
        for text in ["\u{3}", "/exit"] {
            assert!(handle_line(&mut ui, &mut busy, text.into()).unwrap());
        }
        handle_line(&mut ui, &mut busy, " ".into()).unwrap();
        assert!(!busy);
        handle_line(&mut ui, &mut busy, "/new".into()).unwrap();
        assert!(ui.session.is_none());
        assert_eq!(back.commands.try_recv().unwrap(), Command::New);
        assert_eq!(back.commands.try_recv().unwrap(), Command::Discover);
        handle_line(&mut ui, &mut busy, "/queue".into()).unwrap();
        assert!(busy);
    }

    #[test]
    fn only_clear_resets_the_screen_and_only_prompts_echo_the_assistant_label() {
        const CHILD: &str = "MERCURY_TEST_CHAT_OUTPUT";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--nocapture", "only_clear_resets_the_screen"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            let text = String::from_utf8(output.stdout).unwrap();
            assert_eq!(text.matches("\x1b[2J\x1b[H").count(), 1);
            assert!(
                text.contains("New conversation\n\x1b[2J\x1b[HNew conversation\n"),
                "{text:?}"
            );
            assert!(text.contains("☿ Mercury › end of prompt\n"), "{text:?}");
            assert_eq!(text.matches("☿ Mercury › ").count(), 1);
            return;
        }
        let (mut ui, _back) = bridge::pair("default".into(), None);
        for line in ["/new", "/clear", "hello"] {
            handle_line(&mut ui, &mut false, line.into()).unwrap();
        }
        crate::line_input::write("end of prompt\n").unwrap();
        handle_line(&mut ui, &mut false, "/queue".into()).unwrap();
    }

    #[test]
    fn setup_reuses_a_process_only_in_the_selected_profile() {
        let base = std::path::Path::new("data");
        let profile = base.join("profiles").join("work");
        assert!(setup_needs_child(&profile, None));
        assert!(setup_needs_child(&profile, Some(base.as_os_str())));
        assert!(!setup_needs_child(&profile, Some(profile.as_os_str())));
    }

    #[test]
    fn non_chat_commands_ignore_invalid_preferences_and_reject_latest() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("terminal-preferences.json"), "broken").unwrap();
        let mut status = Options::try_parse_from(["mercury-cli", "status"]).unwrap();
        assert!(resolve_launch(&mut status, root.path()).is_ok());
        status.command = Some(Action::Version);
        status.session = Some("latest".into());
        assert!(normalize(&mut status).is_err());
        status.session = None;
        status.latest = true;
        assert!(normalize(&mut status).is_err());
    }

    #[test]
    fn a_query_sets_the_chat_prompt_and_cannot_replace_positional_input() {
        let mut query = Options::try_parse_from(["mercury-cli", "-q", "hello"]).unwrap();
        normalize(&mut query).unwrap();
        assert!(matches!(query.command, Some(Action::Chat { prompt, .. }) if prompt == ["hello"]));
        let mut both =
            Options::try_parse_from(["mercury-cli", "chat", "one", "-q", "two"]).unwrap();
        assert!(normalize(&mut both).is_err());
    }

    #[test]
    fn each_draw_drains_a_bounded_batch() {
        let (mut ui, back) = bridge::pair("default".into(), None);
        for _ in 0..64 {
            back.events.send(Event::Done).unwrap();
        }
        assert_eq!(batch(&mut ui, Event::Done).len(), 64);
        assert_eq!(ui.events.try_recv().unwrap(), Event::Done);
        assert!(ui.events.try_recv().is_err());
    }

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
        let Some(Action::Chat { prompt, .. }) = parsed.command else {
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
