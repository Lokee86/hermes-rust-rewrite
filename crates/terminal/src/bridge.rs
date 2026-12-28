//! Keep terminal drawing independent of gateway I/O.
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    Send(String),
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
