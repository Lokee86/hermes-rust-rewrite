//! Keep terminal drawing independent of gateway I/O.
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Discover,
    Send(String),
    Slash(String),
    Cancel,
    New,
    Respond {
        id: String,
        generation: u64,
        response: Response,
    },
    Quit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Response {
    ApproveOnce,
    Deny,
    Answer(String),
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
    Commands(Vec<SlashCommand>),
    Session(String),
    Delta(String),
    Busy(bool),
    Requests(Vec<PendingRequest>),
    Done,
    Error(String),
    Status(String),
    History { user: bool, text: String },
}

pub struct Ui {
    pub profile: String,
    pub session: Option<String>,
    pub commands: UnboundedSender<Command>,
    pub events: UnboundedReceiver<Event>,
}

pub struct Backend {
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
            commands: input,
            events,
        },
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
        ("/history", "Show conversation history"),
        ("/skills", "List installed skills"),
        ("/plugins", "List installed plugins"),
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
fn gateway_aliases_and_local_actions_are_safe() {
    let rows = catalog(
        &serde_json::json!({"canon":{"/m":"/model","/quit":"/model","/bad\n":"/model"},"commands":{"/model":{"description":"Model\u{1b}"}}}),
    );
    assert_eq!(
        rows.iter().find(|c| c.name == "/m").unwrap().description,
        "Model"
    );
    assert_eq!(rows.iter().filter(|c| c.name == "/quit").count(), 1);
    assert!(!rows.iter().any(|c| c.name.contains('\n')));
    assert_eq!(
        Command::interactive(" /m".into()),
        Command::Slash("/m".into())
    );
}
