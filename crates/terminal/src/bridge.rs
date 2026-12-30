//! Keep terminal drawing independent of gateway I/O.
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Intro,
    Discover,
    Send(String),
    Slash(String),
    Cancel,
    New,
    Quit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RequestKind {
    Approval { allow_once: bool, allow_deny: bool },
    Clarification,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingRequest {
    pub id: String,
    pub generation: u64,
    pub title: String,
    pub details: String,
    pub kind: RequestKind,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    Intro(crate::banner::Info),
    Reset,
    Commands(Vec<SlashCommand>),
    Session(String),
    Delta(String),
    Busy(bool),
    Requests(Vec<PendingRequest>),
    Done,
    Error(String),
    Status(String),
    Notice(String),
    Draft(String),
    // Rendered transcript text stays separate from live deltas so a one-shot
    // command can omit history, including an unfinished reply on attachment.
    History(String),
}

impl Event {
    pub fn user_history(text: &str) -> Self {
        Self::History(format!("You: {text}\n"))
    }
}

pub struct Ui {
    pub profile: String,
    pub session: Option<String>,
    pub commands: UnboundedSender<Command>,
    pub events: UnboundedReceiver<Event>,
}

pub struct Backend {
    pub interactive: bool,
    pub commands: UnboundedReceiver<Command>,
    pub events: UnboundedSender<Event>,
}

pub fn pair(profile: String, session: Option<String>) -> (Ui, Backend) {
    let (commands, input) = unbounded_channel();
    let (events, output) = unbounded_channel();
    (
        Ui {
            profile,
            session,
            commands,
            events: output,
        },
        Backend {
            interactive: false,
            commands: input,
            events,
        },
    )
}

pub fn during_turn(text: &str) -> bool {
    matches!(
        text.split_whitespace().next(),
        Some(
            "/btw"
                | "/queue"
                | "/q"
                | "/steer"
                | "/s"
                | "/goal"
                | "/subgoal"
                | "/loop"
                | "/approve"
                | "/deny"
        )
    )
}

impl Command {
    // Only interactive input may invoke commands. Files, pipes and -q are data.
    pub fn interactive(text: String) -> Self {
        if text.trim_start().starts_with('/') {
            Self::Slash(text.trim().to_owned())
        } else {
            Self::Send(text)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct SlashCommand {
    pub name: String,
    pub description: String,
}

pub fn local_commands() -> Vec<SlashCommand> {
    [
        ("/rewind", "List prompts or rewind to edit prompt N"),
        ("/retry", "Retry the last text turn"),
        (
            "/init",
            "Ask Mercury to create or update project instructions",
        ),
        ("/plan", "Ask Mercury for an implementation plan"),
        ("/review", "Review the work just discussed"),
        (
            "/rollback",
            "List workspace checkpoints or preview a restore",
        ),
        ("/update", "Exit and update the terminal"),
        ("/image", "Attach an image or clear staged images"),
        ("/btw", "Ask a side question outside conversation history"),
        (
            "/diff",
            "Show Git changes, optionally staged, all or --stat",
        ),
        ("/worktree", "List worktrees or preview pruning"),
        (
            "/insights",
            "Count sessions and messages over a time window",
        ),
        ("/debug", "Show local diagnostics without log text"),
        ("/curator", "Show, pause or resume skill maintenance"),
        ("/redraw", "Redraw the terminal"),
        ("/palette", "Open the command palette"),
        ("/footer", "Show or hide the footer"),
        ("/timestamps", "Show or hide timestamps"),
        ("/ts", "Show or hide timestamps"),
        ("/statusbar", "Control the status bar"),
        ("/sb", "Control the status bar"),
        ("/skin", "List or select colors"),
        ("/verbose", "Change tool detail"),
        ("/copy", "Copy an assistant reply"),
        ("/sessions", "List conversations"),
        ("/resume", "List chats or resume by title or ID"),
        ("/branch", "Branch this conversation"),
        ("/fork", "Branch this conversation"),
        ("/undo", "Remove the last N turns"),
        ("/save", "Save a redacted conversation"),
        ("/reload", "Refresh skills"),
        ("/agents", "List active terminal tasks"),
        ("/history", "Show conversation history"),
        ("/skills", "List installed skills"),
        ("/plugins", "Show profile plugins and live commands"),
        (
            "/plugins enable",
            "Enable an installed profile plugin by name",
        ),
        (
            "/plugins disable",
            "Disable an installed profile plugin by name",
        ),
        (
            "/reload plugins",
            "Refresh commands from the profile gateway",
        ),
        ("/mcp", "List MCP servers"),
        ("/profile", "List profiles"),
        ("/memory", "Show profile memory notes"),
        ("/help", "Show terminal help"),
        ("/commands", "List gateway commands"),
        ("/new", "Start a new conversation"),
        ("/reset", "Start a new conversation"),
        ("/clear", "Clear the screen and start a new conversation"),
        ("/status", "Show the current session"),
        ("/session", "Show the current session"),
        ("/cancel", "Interrupt the current turn"),
        ("/stop", "Interrupt the current turn"),
        ("/quit", "Exit Mercury"),
        ("/exit", "Exit Mercury"),
    ]
    .into_iter()
    .map(|(name, description)| SlashCommand {
        name: name.into(),
        description: description.into(),
    })
    .collect()
}

pub fn catalog(manifest: &serde_json::Value) -> Vec<SlashCommand> {
    let mut commands = local_commands();
    if let Some(names) = manifest["canon"].as_object() {
        for (name, canonical) in names {
            let Some(key) = canonical.as_str() else {
                continue;
            };
            if !name.starts_with('/')
                || name.chars().any(char::is_control)
                || commands.iter().any(|c| c.name == *name)
            {
                continue;
            }
            let description = manifest["commands"][key]["description"]
                .as_str()
                .unwrap_or_default();
            let hint = manifest["commands"][key]["args_hint"]
                .as_str()
                .unwrap_or_default();
            let plugin = manifest["commands"][key]["category"] == "Plugin commands";
            let description = format!(
                "{}{}{}",
                if plugin { "Plugin · " } else { "" },
                if hint.is_empty() {
                    String::new()
                } else {
                    format!("{hint}  ")
                },
                description
            );
            commands.push(SlashCommand {
                name: name.clone(),
                description: description.chars().filter(|c| !c.is_control()).collect(),
            });
        }
    }
    commands.sort_by(|a, b| a.name.cmp(&b.name));
    commands
}

#[test]
fn only_live_controls_can_run_during_a_turn() {
    for command in ["/queue next", "/s correction", "  /approve once", "/deny"] {
        assert!(during_turn(command), "{command}");
    }
    for command in ["", "hello", "/new", "/retry", "/queueing", "/approve-all"] {
        assert!(!during_turn(command), "{command}");
    }
}

#[test]
fn gateway_aliases_and_local_actions_are_safe() {
    let rows = catalog(
        &serde_json::json!({"canon":{"/m":"/model","/quit":"/model","/bad\n":"/model"},"commands":{"/model":{"description":"Model\u{1b}"}}}),
    );
    assert_eq!(
        rows.iter().find(|c| c.name == "/m").unwrap().description,
        "Model"
    );
    assert_eq!(rows.iter().filter(|c| c.name == "/quit").count(), 1);
    let plugins = catalog(
        &serde_json::json!({"canon":{"/greet":"/greet"},"commands":{"/greet":{"category":"Plugin commands","args_hint":"NAME","description":"Say hi"}}}),
    );
    assert_eq!(
        plugins
            .iter()
            .find(|row| row.name == "/greet")
            .unwrap()
            .description,
        "Plugin · NAME  Say hi"
    );
    assert!(!rows.iter().any(|c| c.name.contains('\n')));
    assert_eq!(
        Command::interactive(" /m".into()),
        Command::Slash("/m".into())
    );
}
