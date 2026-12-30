//! Gateway-backed terminal state. This layer never runs tools or models itself.
use crate::bridge::{Backend, Command, Event, PendingRequest, RequestKind};
use crate::providers::Route as Config;
use anyhow::{Context, Result, bail, ensure};

/// Byte budget shared by every input path into the terminal gateway.
pub(crate) const PROMPT_LIMIT: usize = mercury_engine::MAX_PROMPT_BYTES;
use mercury_gateway::{
    client::{ClientMessage, ClientOptions, ConnectionState, GatewayClient},
    owner,
};
use serde_json::{Value, json};
use std::path::PathBuf;
use tokio::sync::broadcast::{Receiver, error::RecvError};

pub struct Connection {
    model: Option<String>,
    pub client: GatewayClient,
    messages: Receiver<ClientMessage>,
}

impl Connection {
    pub async fn open(root: &std::path::Path) -> Result<Self> {
        Self::connect(root, None).await
    }
    async fn connect(root: &std::path::Path, explicit: Option<Config>) -> Result<Self> {
        let model = explicit.as_ref().map(|config| config.model.clone());
        let owner = match explicit {
            Some(config) => owner::ensure_configured(root, &config).await,
            None => owner::ensure_local(root, &Config::from_profile_env(Some(root))).await,
        }
        .context("Could not start the profile gateway")?;
        ensure!(
            owner.is_native(),
            "This terminal requires the native Mercury profile gateway"
        );
        let client = GatewayClient::new(ClientOptions::default());
        let messages = client.subscribe();
        owner
            .connect(&client)
            .await
            .context("Could not authenticate to the profile gateway")?;
        Ok(Self {
            client,
            messages,
            model,
        })
    }

    pub async fn sessions(&self) -> Result<Vec<Value>> {
        self.session_rows(false).await
    }
    pub async fn session_rows(&self, all: bool) -> Result<Vec<Value>> {
        let mut rows = Vec::new();
        let mut cursor = Value::Null;
        loop {
            let page = self
                .client
                .request(
                    "session.list",
                    json!({"scope":"stored","limit":200,"cursor":cursor,"archive":if all {"all"}else{"active"}}),
                )
                .await?;
            rows.extend(
                page["sessions"]
                    .as_array()
                    .context("Invalid gateway session list")?
                    .iter()
                    .cloned(),
            );
            let next = page["next_cursor"].clone();
            if next.is_null() {
                return Ok(rows);
            }
            ensure!(
                next != cursor,
                "Gateway session list cursor did not advance"
            );
            cursor = next;
        }
    }
}

pub async fn status(root: &std::path::Path) -> Result<Value> {
    if !root.exists() {
        return Ok(json!({"running":false,"profile_root":root}));
    }
    let Some(owner) = owner::discover(root).await? else {
        return Ok(json!({"running":false,"profile_root":root}));
    };
    Ok(json!({"running":true,"profile_root":root,"gateway":owner.readiness().await?}))
}

pub async fn pending(root: &std::path::Path, session: &str) -> Result<Value> {
    let connection = Connection::open(root).await?;
    let snapshot = connection
        .client
        .request("session.resume", json!({"session_id":session}))
        .await
        .context("Could not inspect this session")?;
    ensure!(
        snapshot["session_id"].as_str() == Some(session),
        "Gateway returned a different session"
    );
    Ok(pending_from_snapshot(&snapshot))
}

fn pending_from_snapshot(snapshot: &Value) -> Value {
    json!({
        "session_id":snapshot["session_id"],"execution_generation":snapshot["execution_generation"],
        "approvals":snapshot["prompts"].as_array().cloned().unwrap_or_default(),
        "questions":snapshot["open_requests"].as_array().cloned().unwrap_or_default(),
    })
}

pub enum Response {
    Choice(String),
    Answer(String),
}

pub async fn respond(
    root: &std::path::Path,
    session: &str,
    prompt: &str,
    generation: u64,
    response: Response,
) -> Result<Value> {
    let connection = Connection::open(root).await?;
    respond_connected(&connection, session, prompt, generation, response).await
}

async fn respond_connected(
    connection: &Connection,
    session: &str,
    prompt: &str,
    generation: u64,
    response: Response,
) -> Result<Value> {
    let snapshot = connection
        .client
        .request("session.resume", json!({"session_id":session}))
        .await
        .context("Could not inspect this session")?;
    ensure!(
        snapshot["session_id"].as_str() == Some(session),
        "Gateway returned a different session"
    );
    validate_response(
        &pending_from_snapshot(&snapshot),
        prompt,
        generation,
        &response,
    )?;
    let (method, params) = match response {
        Response::Choice(choice) => (
            "approval.respond",
            json!({"session_id":session,"prompt_id":prompt,"execution_generation":generation,"choice":choice}),
        ),
        Response::Answer(answer) => (
            "clarify.respond",
            json!({"session_id":session,"request_id":prompt,"execution_generation":generation,"answer":answer}),
        ),
    };
    connection
        .client
        .request(method, params)
        .await
        .context("The gateway refused this response; refresh pending requests before retrying")
}

fn validate_response(
    pending: &Value,
    prompt: &str,
    generation: u64,
    response: &Response,
) -> Result<()> {
    let list = match response {
        Response::Choice(_) => "approvals",
        Response::Answer(_) => "questions",
    };
    let request = pending[list]
        .as_array()
        .into_iter()
        .flatten()
        .find(|request| {
            request["prompt_id"]
                .as_str()
                .or(request["request_id"].as_str())
                == Some(prompt)
        })
        .context("This prompt is no longer pending in the selected session; run 'pending' again")?;
    ensure!(
        request["execution_generation"].as_u64() == Some(generation),
        "This prompt belongs to a different execution generation; run 'pending' again"
    );
    match response {
        Response::Choice(choice) => {
            ensure!(
                matches!(choice.as_str(), "once" | "deny"),
                "Choose once or deny"
            );
            ensure!(
                request["choices"].as_array().is_some_and(|choices| choices
                    .iter()
                    .any(|offered| offered.as_str() == Some(choice.as_str()))),
                "The gateway did not offer that choice for this prompt"
            );
        }
        Response::Answer(answer) => ensure!(
            !answer.trim().is_empty() && answer.len() <= PROMPT_LIMIT,
            "Enter an answer within the gateway prompt limit"
        ),
    }
    Ok(())
}

fn requests(snapshot: &Value) -> Vec<PendingRequest> {
    let mut requests = Vec::new();
    for (key, clarification) in [("prompts", false), ("open_requests", true)] {
        for request in snapshot[key].as_array().into_iter().flatten() {
            let Some(id) = request["prompt_id"]
                .as_str()
                .or(request["request_id"].as_str())
            else {
                continue;
            };
            let Some(generation) = request["execution_generation"].as_u64() else {
                continue;
            };
            let offered = |choice: &str| {
                request["choices"].as_array().is_some_and(|choices| {
                    choices.iter().any(|value| value.as_str() == Some(choice))
                })
            };
            requests.push(PendingRequest {
                id: id.into(),
                generation,
                title: if clarification {
                    request["question"]
                        .as_str()
                        .unwrap_or("The agent has a question")
                } else {
                    request["description"]
                        .as_str()
                        .unwrap_or("Review this Mercury request")
                }
                .into(),
                details: serde_json::to_string_pretty(request).unwrap_or_default(),
                kind: if clarification {
                    RequestKind::Clarification
                } else {
                    RequestKind::Approval {
                        allow_once: offered("once"),
                        allow_deny: offered("deny"),
                    }
                },
            });
        }
    }
    requests.sort_by(|left, right| left.id.cmp(&right.id));
    requests
}

async fn refresh_requests(
    connection: &Connection,
    session: &Session,
    backend: &Backend,
) -> Result<()> {
    let snapshot = connection
        .client
        .request(
            "session.resume",
            json!({"session_id":session.id,"omit_messages":true}),
        )
        .await
        .context("Could not refresh pending requests")?;
    ensure!(
        snapshot["session_id"].as_str() == Some(&session.id),
        "Gateway returned a different session"
    );
    publish_requests(backend, &snapshot);
    Ok(())
}

fn publish_requests(backend: &Backend, snapshot: &Value) {
    emit(backend, Event::Requests(requests(snapshot)));
    emit(backend, Event::Busy(snapshot["running"] == true));
}

struct Session {
    id: String,
    sequence: u64,
    epoch: String,
    generation: u64,
    admission: Option<String>,
    running: bool,
    streamed: String,
    staged: Vec<Value>,
    questions: Vec<String>,
    segment: Option<u64>,
}

impl Session {
    // Receipt reconciliation can finish a turn before its buffered stream
    // reaches this client. Never reopen a completed turn with a late delta.
    fn accepts_output(&self, frame: &Value) -> bool {
        self.running
            && self
                .admission
                .as_deref()
                .is_none_or(|id| frame["admission_id"].as_str() == Some(id))
    }

    // Goals and queued prompts can start without a prompt.submit from this terminal.
    // Only follow a fresh start on the attached session. A one-shot caller owns
    // its own receipt and must never receive a different turn on stdout.
    fn follow_start(&mut self, frame: &Value, backend: &Backend) {
        let Some(generation) = frame["execution_generation"].as_u64() else {
            return;
        };
        if !backend.interactive || self.running || generation <= self.generation {
            return;
        }
        self.generation = generation;
        self.admission = frame["admission_id"].as_str().map(str::to_owned);
        self.running = true;
        self.streamed.clear();
        self.segment = None;
        emit(backend, Event::Busy(true));
        emit(backend, Event::Status("Following the active turn".into()));
    }

    fn replay_history(&self, snapshot: &Value, backend: &Backend) {
        let mut messages = snapshot["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .peekable();
        while let Some(message) = messages.next() {
            let text = message["text"].as_str().unwrap_or_default();
            if text.is_empty() || message["display_kind"] == "hidden" {
                continue;
            }
            let event = match message["role"].as_str() {
                Some("user") => Event::user_history(text),
                Some("assistant") => {
                    // The final assistant row of a live snapshot is the prefix
                    // already counted by delta() and complete(). Keep it open.
                    let live = messages.peek().is_none() && !self.streamed.is_empty();
                    let end = if live { "" } else { "\n" };
                    Event::History(format!("Mercury: {text}{end}"))
                }
                _ => continue,
            };
            emit(backend, event);
        }
    }

    fn snapshot(snapshot: &Value) -> Result<Self> {
        let generation = snapshot["execution_generation"].as_u64().unwrap_or(0);
        let admission = snapshot["pending"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|receipt| {
                receipt["status"] == "started"
                    && receipt["execution_generation"].as_u64() == Some(generation)
            })
            .and_then(|receipt| receipt["admission_id"].as_str())
            .map(str::to_owned);
        Ok(Self {
            id: snapshot["session_id"]
                .as_str()
                .context("Gateway did not return a session ID")?
                .into(),
            sequence: snapshot["last_sequence"].as_u64().unwrap_or(0),
            epoch: snapshot["replay_epoch"].as_str().unwrap_or_default().into(),
            generation,
            admission,
            running: snapshot["running"] == true,
            streamed: if snapshot["running"] == true {
                reply_prefix(snapshot).into()
            } else {
                String::new()
            },
            staged: Vec::new(),
            questions: Vec::new(),
            segment: None,
        })
    }
}

fn reply_prefix(snapshot: &Value) -> &str {
    snapshot["messages"]
        .as_array()
        .and_then(|messages| messages.last())
        .filter(|message| message["role"] == "assistant" && message["display_kind"] != "hidden")
        .and_then(|message| message["text"].as_str())
        .unwrap_or_default()
}

fn emit(backend: &Backend, event: Event) {
    let _ = backend.events.send(event);
}

async fn attach(connection: &Connection, id: Option<&str>, backend: &Backend) -> Result<Session> {
    open_chat(connection, id, backend, false).await
}
async fn open_chat(
    connection: &Connection,
    id: Option<&str>,
    backend: &Backend,
    reset: bool,
) -> Result<Session> {
    let created;
    let id = match id {
        Some(id) => id,
        None => {
            let mut params = json!({"request_id":uuid::Uuid::new_v4().to_string(),"source":"cli"});
            if let Some(model) = &connection.model {
                params["model"] = json!(model);
            }
            created = connection
                .client
                .request("session.create", params)
                .await
                .context("Could not create a session")?;
            created["session_id"]
                .as_str()
                .context("Gateway did not return a session ID")?
        }
    };
    let snapshot = connection
        .client
        .request("session.resume", json!({"session_id":id}))
        .await
        .context("Could not resume this session")?;
    resume_snapshot(id, snapshot, backend, reset)
}

fn resume_snapshot(id: &str, snapshot: Value, backend: &Backend, reset: bool) -> Result<Session> {
    let session = Session::snapshot(&snapshot)?;
    ensure!(session.id == id, "Gateway returned a different session");
    if reset {
        emit(backend, Event::Reset);
    }
    emit(backend, Event::Session(session.id.clone()));
    session.replay_history(&snapshot, backend);
    emit(backend, Event::Busy(session.running));
    emit(backend, Event::Requests(requests(&snapshot)));
    if session.running {
        emit(backend, Event::Status("Following the active turn".into()));
    }
    if snapshot["pending_approval"].is_object()
        || snapshot["prompts"]
            .as_array()
            .is_some_and(|prompts| !prompts.is_empty())
    {
        emit(
            backend,
            Event::Status(
                "Approval pending in this session; use Mercury's approval controls to respond"
                    .into(),
            ),
        );
    }
    Ok(session)
}

/// Adopt the gateway's authoritative session state. Returns the part of the
/// reply this client has not printed yet, so a dropped event window never
/// leaves a visible gap in the answer.
fn adopt_snapshot(session: &mut Session, snapshot: &Value) -> Option<String> {
    let running = snapshot["running"] == true;
    let text = reply_prefix(snapshot).to_owned();
    session.sequence = snapshot["last_sequence"]
        .as_u64()
        .unwrap_or(session.sequence);
    session.epoch = snapshot["replay_epoch"].as_str().unwrap_or_default().into();
    session.generation = snapshot["execution_generation"]
        .as_u64()
        .unwrap_or(session.generation);
    session.running = running;
    session.admission = if running {
        snapshot["pending"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|receipt| {
                receipt["status"] == "started"
                    && receipt["execution_generation"].as_u64() == Some(session.generation)
            })
            .and_then(|receipt| receipt["admission_id"].as_str())
            .map(str::to_owned)
    } else {
        None
    };
    let tail = text
        .strip_prefix(session.streamed.as_str())
        .map(str::to_owned);
    session.streamed = text;
    session.segment = None;
    tail.filter(|tail| !tail.is_empty())
}

/// Recover from a dropped event window using the stored transcript. A fast
/// provider or a slow renderer must never leave a reply hidden behind /history.
async fn resync(connection: &Connection, session: &mut Session, backend: &Backend) -> Result<()> {
    let snapshot = connection
        .client
        .request("session.resume", json!({"session_id":session.id}))
        .await
        .context("Could not resynchronize this session")?;
    ensure!(
        snapshot["session_id"].as_str() == Some(session.id.as_str()),
        "Gateway returned a different session"
    );
    let was_running = session.running;
    if let Some(tail) = adopt_snapshot(session, &snapshot) {
        emit(backend, Event::Delta(tail));
    }
    emit(backend, Event::Requests(requests(&snapshot)));
    if session.running {
        emit(backend, Event::Busy(true));
        emit(backend, Event::Status("Recovered the live turn".into()));
    } else if was_running {
        emit(backend, Event::Done);
        emit(backend, Event::Busy(false));
    }
    Ok(())
}

/// UTF-16 code units, the unit the gateway uses for stream offsets.
fn utf16_len(text: &str) -> u64 {
    text.chars().map(|ch| ch.len_utf16() as u64).sum()
}

/// Byte index after skipping `units` UTF-16 code units, or None when the text
/// ends first or a surrogate pair would be split.
fn utf16_skip(text: &str, units: u64) -> Option<usize> {
    let mut seen = 0;
    for (index, ch) in text.char_indices() {
        if seen == units {
            return Some(index);
        }
        seen += ch.len_utf16() as u64;
        if seen > units {
            return None;
        }
    }
    (seen == units).then_some(text.len())
}

pub async fn run(
    root: PathBuf,
    selected: Option<String>,
    mut backend: Backend,
    provider: Option<Config>,
) -> Result<()> {
    let result = run_connected(root, selected, &mut backend, provider).await;
    if let Err(error) = &result {
        emit(&backend, Event::Error(format!("{error:#}")));
        emit(&backend, Event::Busy(false));
    }
    result
}

async fn run_connected(
    root: PathBuf,
    selected: Option<String>,
    backend: &mut Backend,
    provider: Option<Config>,
) -> Result<()> {
    let mut connection = Connection::connect(&root, provider).await?;
    emit(backend, Event::Status("Connected to Mercury".into()));
    let mut session = match selected.as_deref() {
        Some(query) => {
            let id = crate::sessions::resolve(&connection, query).await?;
            Some(attach(&connection, Some(&id), backend).await?)
        }
        None => None,
    };
    loop {
        tokio::select! {
            command = backend.commands.recv() => {
                let Some(command) = command else { return Ok(()) };
                if command == Command::Quit { return Ok(()); }
                if let Err(error) = command_received(command, &connection, &mut session, backend).await {
                    emit(backend, Event::Error(format!("{error:#}")));
                    emit(backend, Event::Busy(session.as_ref().is_some_and(|session| session.running)));
                }
            }
            message = connection.messages.recv() => {
                received(message, &connection, session.as_mut(), backend).await?;
            }
        }
    }
}

async fn local_output(
    connection: &Connection,
    session: Option<&Session>,
    command: &str,
) -> Result<Option<String>> {
    use crate::operations;
    let name = command
        .trim_start_matches('/')
        .strip_suffix(" list")
        .unwrap_or_else(|| command.trim_start_matches('/'));
    if let Some(text) = extra_output(connection, session, command).await? {
        return Ok(Some(text));
    }
    if name == "history" {
        let Some(chat) = session else {
            return Ok(Some("No conversation yet.".into()));
        };
        return Ok(Some(operations::history(connection, &chat.id).await?));
    }
    if operations::listing(name).is_some() {
        return Ok(Some(operations::format_rows(
            &operations::inventory(connection, name).await?,
        )?));
    }
    Ok(None)
}

async fn extra_output(
    connection: &Connection,
    session: Option<&Session>,
    line: &str,
) -> Result<Option<String>> {
    if let Some(result) =
        crate::recovery::slash(connection, session.map(|session| session.id.as_str()), line).await?
    {
        return Ok(Some(result));
    }
    if let Some(text) = crate::reports::slash(connection, line).await? {
        return Ok(Some(text));
    }
    let output = match line {
        "/copy" => {
            return crate::operations::copy_reply(
                connection,
                session.context("No conversation yet")?.id.as_str(),
                "",
            )
            .await
            .map(Some);
        }
        _ if line.starts_with("/copy ") => {
            return crate::operations::copy_reply(
                connection,
                session.context("No conversation yet")?.id.as_str(),
                line[6..].trim(),
            )
            .await
            .map(Some);
        }
        "/resume" | "/sessions" => crate::sessions::titles(&connection.sessions().await?),
        "/agents" => serde_json::to_string_pretty(
            &connection.client.request("agents.list", json!({})).await?["processes"],
        )?,
        "/reload" | "/reload skills" => connection
            .client
            .request("skills.reload", json!({}))
            .await?["output"]
            .as_str()
            .context("Missing skill status")?
            .to_owned(),
        "/save" => "Usage: /save json|jsonl|md|html [filename]".into(),
        _ if line.starts_with("/save ") => {
            let chat = session.context("No conversation yet")?;
            let (format, path) = line[6..]
                .trim()
                .split_once(' ')
                .map_or((line[6..].trim(), None), |(f, p)| (f, Some(p.trim())));
            ensure!(
                matches!(format, "json" | "jsonl" | "md" | "html"),
                "Expected json, jsonl, md or html"
            );
            let fallback = format!("mercury-{}.{format}", uuid::Uuid::new_v4());
            crate::sessions::export(
                connection,
                &chat.id,
                format,
                Some(std::path::Path::new(path.unwrap_or(&fallback))),
            )
            .await?
        }
        _ => return Ok(None),
    };
    Ok(Some(output))
}

fn image_type(name: &str) -> Result<&'static str> {
    Ok(
        match name
            .rsplit('.')
            .next()
            .unwrap_or_default()
            .to_lowercase()
            .as_str()
        {
            "jpg" | "jpeg" => "image/jpeg",
            "webp" => "image/webp",
            "gif" => "image/gif",
            "png" => "image/png",
            _ => bail!("Unsupported image type"),
        },
    )
}

async fn image_command(c: &Connection, chat: &mut Session, arg: &str) -> Result<String> {
    ensure!(
        !chat.running,
        "Finish the active turn before attaching images"
    );
    if arg == "clear" {
        while let Some(item) = chat.staged.last() {
            c.client
                .request(
                    "image.detach",
                    json!({"session_id":chat.id,"path":item["path"]}),
                )
                .await?;
            chat.staged.pop();
        }
        return Ok("Cleared pending images".into());
    }
    ensure!(!arg.is_empty(), "Usage: /image PATH or /image clear");
    let path = std::path::absolute(arg)?;
    ensure!(path.is_file(), "Select a local image file");
    let reply = c
        .client
        .request("image.attach", json!({"session_id":chat.id,"path":path}))
        .await?;
    let name = reply["name"].as_str().context("Image name missing")?;
    let staged = reply["path"].as_str().context("Image path missing")?;
    let mime = image_type(name)?;
    chat.staged.push(json!({"path":staged,"mime":mime}));
    Ok(format!(
        "Attached {name} for the next prompt. Use /image clear to remove pending images."
    ))
}

async fn side_question(c: &Connection, chat: &mut Session, arg: &str) -> Result<String> {
    ensure!(!arg.is_empty(), "Usage: /btw QUESTION");
    ensure!(chat.questions.len() < 8, "Wait for pending side questions");
    let reply = c
        .client
        .request("prompt.btw", json!({"session_id":chat.id,"text":arg}))
        .await?;
    chat.questions.push(
        reply["task_id"]
            .as_str()
            .context("Missing side question identifier")?
            .to_owned(),
    );
    Ok("Side question submitted".into())
}

async fn ancillary(
    c: &Connection,
    session: &mut Option<Session>,
    backend: &Backend,
    line: &str,
) -> Result<bool> {
    let (cmd, arg) = line.split_once(' ').unwrap_or((line, ""));
    if !matches!(cmd, "/btw" | "/image")
        && !session
            .as_ref()
            .is_some_and(|s| s.running && crate::bridge::during_turn(line))
    {
        return Ok(false);
    }
    if session.is_none() {
        ensure!(
            cmd == "/image" && !arg.trim().is_empty() && arg.trim() != "clear",
            "Start a conversation first"
        );
        *session = Some(attach(c, None, backend).await?);
    }
    let chat = session.as_mut().context("Missing session")?;
    let response = match cmd {
        "/image" => image_command(c, chat, arg.trim()).await?,
        "/btw" => side_question(c, chat, arg.trim()).await?,
        _ => {
            let reply = c
                .client
                .request("slash.exec", json!({"session_id":chat.id,"command":line}))
                .await?;
            reply["output"]
                .as_str()
                .context("Missing command output")?
                .to_owned()
        }
    };
    if chat.running {
        emit(backend, Event::Notice(response));
    } else {
        emit(backend, Event::Delta(response));
        emit(backend, Event::Done);
    }
    Ok(true)
}

async fn edit_history(
    connection: &Connection,
    session: &mut Option<Session>,
    backend: &Backend,
    name: &str,
    args: &str,
) -> Result<()> {
    let chat = session.as_ref().context("Start a conversation first")?;
    ensure!(
        !chat.running && chat.staged.is_empty(),
        "Finish the active turn and clear pending attachments first"
    );
    let sid = chat.id.clone();
    let edit = crate::sessions::edit(connection, &sid, name, args).await?;
    match edit {
        crate::sessions::Edit::Preview(text) => {
            emit(backend, Event::Delta(text));
            emit(backend, Event::Done);
        }
        crate::sessions::Edit::Applied(prompt) => {
            *session = Some(open_chat(connection, Some(&sid), backend, true).await?);
            match prompt {
                Some(crate::sessions::Prompt::Retry(text)) => {
                    emit(backend, Event::user_history(&text));
                    submit_text(connection, session, backend, text).await?;
                }
                Some(crate::sessions::Prompt::Draft(text)) => emit(backend, Event::Draft(text)),
                None => {}
            }
        }
    }
    Ok(())
}

fn canonical_command(text: &str) -> &str {
    match text {
        "/" | "/commands" | "/?" => "/help",
        "/q" => "/queue",
        _ => text,
    }
}

async fn refresh_commands(
    connection: &Connection,
    session: Option<&Session>,
    backend: &Backend,
) -> Result<Value> {
    let params = session.map_or_else(|| json!({}), |chat| json!({"session_id":chat.id}));
    let manifest = connection
        .client
        .request("commands.catalog", params)
        .await?;
    emit(backend, Event::Commands(crate::bridge::catalog(&manifest)));
    Ok(manifest)
}

async fn handle_catalog_command(
    connection: &Connection,
    session: Option<&Session>,
    backend: &Backend,
    text: &str,
) -> Result<bool> {
    if text.split_whitespace().next() == Some("/plugins") {
        let (plugins, change) = crate::plugins::run(&connection.client, text).await?;
        let manifest = refresh_commands(connection, session, backend).await?;
        let mut report = crate::plugins::report(&plugins, &manifest);
        if let Some(change) = change {
            report.push_str(&format!("\n{}", crate::cli::terminal_text(&change)));
        }
        emit(backend, Event::Delta(report));
        emit(backend, Event::Done);
        return Ok(true);
    }
    if matches!(text, "/reload" | "/reload plugins" | "/reload skills") {
        refresh_commands(connection, session, backend).await?;
        if text == "/reload plugins" {
            emit(backend, Event::Delta("Plugin commands refreshed".into()));
            emit(backend, Event::Done);
            return Ok(true);
        }
    }
    Ok(false)
}

async fn run_slash(
    connection: &Connection,
    session: &mut Option<Session>,
    backend: &Backend,
    text: &str,
) -> Result<()> {
    ensure!(text.len() <= PROMPT_LIMIT, "Command too long");
    if handle_catalog_command(connection, session.as_ref(), backend, text).await? {
        return Ok(());
    }
    if let Some(prompt) = crate::sessions::instruction(text)? {
        return submit_text(connection, session, backend, prompt).await;
    }
    if ancillary(connection, session, backend, text).await? {
        return Ok(());
    }
    let command = canonical_command(text);
    if let Some(output) = local_output(connection, session.as_ref(), command).await? {
        emit(backend, Event::Delta(crate::cli::terminal_text(&output)));
        emit(backend, Event::Done);
        return Ok(());
    }
    let (name, args) = command.split_once(' ').unwrap_or((command, ""));
    if matches!(name, "/undo" | "/rewind" | "/retry") {
        return edit_history(connection, session, backend, name, args.trim()).await;
    }
    if matches!(name, "/resume" | "/branch" | "/fork") {
        ensure!(
            session.as_ref().is_none_or(|chat| !chat.running),
            "Finish the active turn first"
        );
        let sid = crate::sessions::change(
            connection,
            session.as_ref().map(|chat| chat.id.as_str()),
            name,
            args.trim(),
        )
        .await?;
        *session = Some(open_chat(connection, Some(&sid), backend, true).await?);
        return Ok(());
    }
    if session.is_none() && command.split_whitespace().next() != Some("/help") {
        *session = Some(attach(connection, None, backend).await?);
    }
    let mut params = json!({"command":command});
    if let Some(chat) = session.as_ref() {
        params["session_id"] = json!(chat.id);
    }
    if matches!(name, "/learn" | "/refine") {
        params["request_id"] = json!(uuid::Uuid::new_v4().to_string());
    }
    let reply = connection.client.request("slash.exec", params).await?;
    if command == "/help" {
        let manifest = refresh_commands(connection, session.as_ref(), backend).await?;
        let lines = crate::bridge::catalog(&manifest)
            .into_iter()
            .map(|row| format!("{:20} {}", row.name, row.description))
            .collect::<Vec<_>>();
        emit(backend, Event::Delta(lines.join("\n")));
        emit(backend, Event::Done);
        return Ok(());
    }
    let output = reply["output"]
        .as_str()
        .context("The command did not return terminal output")?;
    emit(backend, Event::Delta(crate::cli::terminal_text(output)));
    emit(backend, Event::Done);
    Ok(())
}

async fn submit_text(
    connection: &Connection,
    session: &mut Option<Session>,
    backend: &Backend,
    text: String,
) -> Result<()> {
    ensure!(!text.trim().is_empty(), "Enter a message");
    ensure!(
        text.len() <= PROMPT_LIMIT,
        "Message exceeds the gateway prompt limit"
    );
    if session.is_none() {
        *session = Some(attach(connection, None, backend).await?);
    }
    let session = session.as_mut().context("No session")?;
    ensure!(
        !session.running,
        "This session already has an active turn; cancel it or wait for completion"
    );
    session.streamed.clear();
    session.segment = None;
    let receipt = connection.client.request("prompt.submit", json!({
                "session_id":session.id,"submission_id":uuid::Uuid::new_v4().to_string(),"text":text,"attachments":session.staged,
            })).await.context("Could not submit the message")?;
    session.staged.clear();
    if let Some(target) = receipt["routed_session_id"]
        .as_str()
        .filter(|id| *id != session.id)
    {
        return follow_routed(connection, session, backend, target, &receipt)
            .await
            .with_context(|| {
                format!("Message routed to {target}. Resume that session before retrying")
            });
    }
    session.admission = receipt["admission_id"].as_str().map(str::to_owned);
    session.generation = receipt["execution_generation"]
        .as_u64()
        .unwrap_or(session.generation);
    ensure!(
        session.admission.is_some(),
        "Gateway did not return an admission ID; inspect this session before retrying"
    );
    session.running = true;
    emit(backend, Event::Busy(true));
    emit(
        backend,
        Event::Status(format!(
            "Turn {}",
            receipt["status"].as_str().unwrap_or("accepted")
        )),
    );
    Ok(())
}

fn publish_route(target: &str, backend: &Backend) {
    emit(backend, Event::Session(target.into()));
    emit(
        backend,
        Event::Notice(format!("Plugin routed this turn to {target}")),
    );
}

// A resumed session can already be idle or processing a different turn.
// Its partial text belongs to this submission only while its admission is active.
fn publish_routed_stream(
    routed: &Session,
    admission: &str,
    snapshot: &Value,
    backend: &Backend,
) -> bool {
    if !routed.running || routed.admission.as_deref() != Some(admission) {
        return false;
    }
    publish_route(&routed.id, backend);
    if !routed.streamed.is_empty() {
        emit(backend, Event::Delta(routed.streamed.clone()));
    }
    publish_requests(backend, snapshot);
    true
}

// A profile hook can redirect an accepted submission. Subscribe to the new
// replay epoch without resubmitting or replaying unrelated history to stdout.
async fn follow_routed(
    connection: &Connection,
    session: &mut Session,
    backend: &Backend,
    target: &str,
    receipt: &Value,
) -> Result<()> {
    let admission = receipt["admission_id"]
        .as_str()
        .context("Missing routed admission ID")?;
    ensure!(
        receipt["routed_from_session_id"] == session.id,
        "Unexpected route origin"
    );
    let snapshot = connection
        .client
        .request("session.resume", json!({"session_id":target}))
        .await?;
    let mut routed = Session::snapshot(&snapshot)?;
    ensure!(routed.id == target, "Unexpected route destination");
    if !publish_routed_stream(&routed, admission, &snapshot, backend) {
        // A fast reply can finish between the submit acknowledgement and resume.
        // Only the receipt for this admission owns the answer.
        let result = turn_result(connection, target, admission)
            .await?
            .context("The routed turn could not be identified")?;
        ensure!(
            !routed.running,
            "Another turn has started in the destination"
        );
        publish_route(target, backend);
        routed.running = true;
        complete(&result, &mut routed, backend);
    }
    *session = routed;
    Ok(())
}

async fn turn_result(connection: &Connection, id: &str, admission: &str) -> Result<Option<Value>> {
    let receipt = connection
        .client
        .request(
            "prompt.receipt",
            json!({"session_id":id,"admission_id":admission,"include_result":true}),
        )
        .await?;
    Ok((receipt["status"] == "terminal").then(|| json!({
        "status":receipt["outcome"],"text":receipt["result"]["text"],"error":receipt["result"]["error"]
    })))
}

async fn command_received(
    command: Command,
    connection: &Connection,
    session: &mut Option<Session>,
    backend: &Backend,
) -> Result<()> {
    match command {
        Command::Intro => {
            if let Ok(data) = tokio::time::timeout(
                std::time::Duration::from_millis(1200),
                crate::banner::Info::load(connection),
            )
            .await
            {
                emit(backend, Event::Intro(data));
            }
        }
        Command::Discover => {
            if let Err(error) = refresh_commands(connection, session.as_ref(), backend).await {
                emit(
                    backend,
                    Event::Notice(format!("Could not refresh commands: {error}")),
                );
            }
        }
        Command::Slash(text) => {
            let active = session.as_ref().is_some_and(|s| s.running);
            if let Err(error) = run_slash(connection, session, backend, &text).await {
                if !active {
                    return Err(error);
                }
                emit(backend, Event::Notice(format!("{error:#}")));
            }
        }
        Command::Send(text) => submit_text(connection, session, backend, text).await?,
        Command::Cancel => {
            let session = session.as_mut().context("No active session")?;
            ensure!(session.running, "No active turn to cancel");
            let params = match &session.admission {
                Some(id) => json!({"session_id":session.id,"admission_id":id}),
                None => json!({"session_id":session.id,"execution_generation":session.generation}),
            };
            let method = if session.admission.is_some() {
                "prompt.cancel"
            } else {
                "session.interrupt"
            };
            connection
                .client
                .request(method, params)
                .await
                .context("Could not cancel this turn")?;
            emit(backend, Event::Status("Cancellation requested".into()));
        }
        Command::New => {
            ensure!(
                session.as_ref().is_none_or(|session| !session.running),
                "Cancel the active turn before starting a new session"
            );
            *session = Some(attach(connection, None, backend).await?);
        }
        Command::Quit => {}
    }
    Ok(())
}

async fn received(
    message: std::result::Result<ClientMessage, RecvError>,
    connection: &Connection,
    session: Option<&mut Session>,
    backend: &Backend,
) -> Result<()> {
    let frame = match message {
        Ok(ClientMessage::Event(frame)) => frame,
        Ok(ClientMessage::State(ConnectionState::Closed | ConnectionState::Error))
        | Err(RecvError::Closed) => {
            bail!(
                "Gateway disconnected; resume with --session to inspect this turn before sending again"
            );
        }
        // A slow renderer drops broadcast frames. The transcript is authoritative and
        // the turn is usually still running, so adopt the snapshot instead of ending it.
        Err(RecvError::Lagged(_)) => {
            if let Some(chat) = session {
                resync(connection, chat, backend).await?;
            }
            return Ok(());
        }
        _ => return Ok(()),
    };
    let frame = frame.get("params").unwrap_or(&frame);
    if matches!(
        frame["type"].as_str(),
        Some("teams.membership.withdrawn" | "teams.policy.changed")
    ) {
        bail!("Gateway permission changed; reconnect to inspect the session");
    }
    let Some(session) = session else {
        return Ok(());
    };
    if frame["session_id"].as_str() != Some(&session.id) {
        return Ok(());
    }
    if frame["type"] == "session.replay_gap" {
        resync(connection, session, backend).await?;
        return Ok(());
    }
    if let Some(sequence) = frame["seq"].as_u64() {
        ensure!(
            frame["replay_epoch"].as_str().unwrap_or_default() == session.epoch,
            "Gateway replay epoch changed; resume this session"
        );
        if sequence <= session.sequence {
            return Ok(());
        }
        if sequence > session.sequence + 1 {
            resync(connection, session, backend).await?;
            return Ok(());
        }
        session.sequence = sequence;
    }
    session_event(frame, connection, session, backend).await
}

async fn session_event(
    frame: &Value,
    connection: &Connection,
    session: &mut Session,
    backend: &Backend,
) -> Result<()> {
    let payload = &frame["payload"];
    let own_turn = session.accepts_output(frame);
    match frame["type"].as_str().unwrap_or_default() {
        "message.start" => session.follow_start(frame, backend),
        "btw.complete" => {
            if let Some(index) = session
                .questions
                .iter()
                .position(|id| payload["task_id"] == *id)
            {
                session.questions.remove(index);
                let question = payload["question"].as_str().unwrap_or_default();
                let answer = payload["text"].as_str().unwrap_or("No side reply");
                emit(backend, Event::Notice(format!("↳ {question}\n{answer}")));
            }
        }
        "message.delta" if own_turn => {
            if delta(payload, session, backend) {
                resync(connection, session, backend).await?;
            }
        }
        "message.interim" if own_turn => interim(payload, session, backend),
        "message.correction" if own_turn => {
            emit(
                backend,
                Event::user_history(payload["text"].as_str().unwrap_or_default()),
            );
            emit(backend, Event::Busy(true));
            emit(
                backend,
                Event::Status("The active turn received a steer".into()),
            );
            session.streamed.clear();
            session.segment = payload["segment"]
                .as_u64()
                .and_then(|segment| segment.checked_add(1));
        }
        "message.complete" if own_turn => {
            complete(payload, session, backend);
            refresh_requests(connection, session, backend).await?;
        }
        kind => session_status(kind, payload, connection, session, backend).await?,
    }
    Ok(())
}

async fn session_status(
    kind: &str,
    payload: &Value,
    connection: &Connection,
    session: &mut Session,
    backend: &Backend,
) -> Result<()> {
    match kind {
        "approval.request" | "clarify.request" | "clarification.request" | "request.open" => {
            refresh_requests(connection, session, backend).await?;
            emit(backend, Event::Status("Request pending".into()));
        }
        "approval.settled" | "approval.cancelled" | "clarify.settled" => {
            refresh_requests(connection, session, backend).await?;
        }
        "tool.start" => emit(
            backend,
            Event::Status(format!(
                "Running {}",
                payload["name"].as_str().unwrap_or("tool")
            )),
        ),
        "error" | "message.error" => {
            emit(
                backend,
                Event::Error(
                    payload["message"]
                        .as_str()
                        .or(payload["error"].as_str())
                        .unwrap_or("Gateway reported an error")
                        .into(),
                ),
            );
        }
        "session.info" if session.running => {
            if let Some(id) = session.admission.as_deref()
                && let Some(result) = turn_result(connection, &session.id, id).await?
            {
                complete(&result, session, backend);
                refresh_requests(connection, session, backend).await?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Emit one streamed chunk, skipping any part the snapshot already delivered.
/// Returns true when the chunk starts past what this client holds, which means
/// frames are missing between them and the turn needs a fresh snapshot.
/// The suffix of the stored answer this client has not shown yet.
///
/// A provider that rewrites or replays text can leave the streamed buffer no
/// longer a prefix of the stored reply. Printing from the first difference is
/// better than printing nothing and silently hiding the end of the answer.
fn unstreamed_text<'a>(text: &'a str, streamed: &str) -> Option<&'a str> {
    if let Some(tail) = text.strip_prefix(streamed) {
        return (!tail.is_empty()).then_some(tail);
    }
    let mut split = 0;
    for (left, right) in text.chars().zip(streamed.chars()) {
        if left != right {
            break;
        }
        split += left.len_utf8();
    }
    (split < text.len()).then(|| &text[split..])
}

fn delta(payload: &Value, session: &mut Session, backend: &Backend) -> bool {
    let segment = payload["segment"].as_u64();
    if session.segment.is_some() && session.segment != segment {
        if !session.streamed.is_empty() {
            emit(backend, Event::Delta("\n\n".into()));
        }
        session.streamed.clear();
    }
    session.segment = segment;
    let Some(text) = payload["text"].as_str() else {
        return false;
    };
    let held = utf16_len(&session.streamed);
    let text = match payload["offset"].as_u64() {
        Some(offset) if offset > held => return true,
        Some(offset) => match utf16_skip(text, held - offset) {
            Some(index) => &text[index..],
            None => return false,
        },
        None => text,
    };
    if text.is_empty() {
        return false;
    }
    session.streamed.push_str(text);
    emit(backend, Event::Delta(text.into()));
    false
}

fn interim(payload: &Value, session: &mut Session, backend: &Backend) {
    if payload["already_streamed"] != true
        && let Some(text) = payload["text"].as_str()
    {
        emit(backend, Event::Delta(text.into()));
    }
    emit(backend, Event::Delta("\n\n".into()));
    session.streamed.clear();
    session.segment = payload["segment"]
        .as_u64()
        .and_then(|segment| segment.checked_add(1));
}

fn complete(payload: &Value, session: &mut Session, backend: &Backend) {
    if !session.running {
        return;
    }
    if let Some(tail) = payload["text"]
        .as_str()
        .and_then(|text| unstreamed_text(text, &session.streamed))
    {
        emit(backend, Event::Delta(tail.into()));
    }
    session.running = false;
    session.admission = None;
    match payload["status"].as_str() {
        Some("complete") => {
            emit(backend, Event::Done);
            emit(backend, Event::Busy(false));
        }
        Some("cancelled" | "interrupted") => {
            emit(backend, Event::Done);
            emit(backend, Event::Busy(false));
            emit(backend, Event::Status("Turn cancelled".into()));
        }
        _ => {
            emit(
                backend,
                Event::Error(
                    payload["error"]
                        .as_str()
                        .unwrap_or("The gateway could not complete this turn")
                        .into(),
                ),
            );
            emit(backend, Event::Busy(false));
        }
    }
}

#[cfg(test)]
mod tests;
