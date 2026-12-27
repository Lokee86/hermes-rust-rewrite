//! A line-oriented terminal viewer of a native session. Every mutation
//! is an explicit owner request. Reopening a socket never resends input.
use super::INPUT_LIMIT as MAX_PROMPT_BYTES;
use super::{
    ClientMessage, ConnectionState, Cursor, GatewayClient, Language, Receiver, RecvError, Target,
    connect, request_id, resume, write_line,
};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, BufRead, IsTerminal, Read, Write},
};
use tokio::sync::mpsc;

struct Terminal<'a> {
    target: &'a Target,
    client: GatewayClient,
    events: Receiver<ClientMessage>,
    cursor: Cursor,
    session_cursor: Option<String>,
    session: String,
    methods: BTreeSet<String>,
    approvals: BTreeMap<String, u64>,
    unknown: BTreeMap<String, u64>,
    rewind: Option<Value>,
    human: bool,
    listening: bool,
}

pub(super) fn read_prompt(input: impl io::Read, terminal: bool) -> Result<String> {
    ensure!(!terminal, "Pipe a UTF-8 message to --stdin");
    let mut text = String::new();
    input
        .take(MAX_PROMPT_BYTES as u64 + 1)
        .read_to_string(&mut text)
        .context("Read the UTF-8 message")?;
    ensure!(
        text.len() <= MAX_PROMPT_BYTES,
        "The message exceeds the prompt limit"
    );
    ensure!(!text.trim().is_empty(), "The input message is empty");
    Ok(text)
}

fn input() -> mpsc::Receiver<Result<String>> {
    let (tx, rx) = mpsc::channel(8);
    std::thread::spawn(move || {
        let mut input = io::stdin().lock();
        loop {
            match next_line(&mut input) {
                Ok(Some(line)) => {
                    if tx.blocking_send(Ok(line)).is_err() {
                        break;
                    }
                }
                Ok(None) => break,
                Err(error) => {
                    let _ = tx.blocking_send(Err(error));
                    break;
                }
            }
        }
    });
    rx
}

fn next_line(reader: &mut impl BufRead) -> Result<Option<String>> {
    let mut line = String::new();
    let n = reader
        .by_ref()
        .take(MAX_PROMPT_BYTES as u64 + 2)
        .read_line(&mut line)?;
    if n == 0 {
        return Ok(None);
    }
    let line = line.strip_suffix('\n').unwrap_or(&line);
    let line = line.strip_suffix('\r').unwrap_or(line);
    ensure!(
        line.len() <= MAX_PROMPT_BYTES,
        "Input line exceeds the prompt limit"
    );
    Ok(Some(line.to_owned()))
}

fn selected(args: &[String]) -> Result<Option<&str>> {
    match args {
        [] => Ok(None),
        [flag, id] if flag == "--session" && !id.trim().is_empty() => Ok(Some(id)),
        _ => bail!("Use --interactive with an optional --session ID"),
    }
}

pub(super) async fn run(target: Target, args: Vec<String>) -> Result<()> {
    let human = io::stdin().is_terminal() && io::stdout().is_terminal();
    let session = selected(&args)?;
    let mut terminal = Terminal::open(&target, session, human).await?;
    let mut lines = input();
    terminal.hint();
    loop {
        tokio::select! {
            line=lines.recv()=>{
                let Some(line)=line.transpose()? else {break};
                if line.trim()==":quit"{break}
                if let Err(err)=terminal.execute(&line).await {
                    terminal.show("chat.error",json!({"message":format!("{err:#}")}))?;
                }
            }
            event=terminal.events.recv(), if terminal.listening =>{
                terminal.event(event).await?;
            }
        }
    }
    terminal.client.close();
    Ok(())
}
fn single_line(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control()
                || matches!(c,'\u{2028}'|'\u{2029}'|'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
            {
                ' '
            } else {
                c
            }
        })
        .collect()
}

const MISSING_ARGUMENT: &str = "Unknown control or missing argument. Use :help";

const CONTROLS: &[(&str, &str)] = &[
    (":new", "session.create"),
    (":sessions", "session.list"),
    (":sessions more", "session.list"),
    (":attach ID", "session.resume"),
    (":reconnect", "session.resume"),
    (":status", "session.resume"),
    (":branch [title]", "session.branch"),
    (":cancel ADMISSION", "prompt.cancel"),
    (":resolve ADMISSION", "prompt.resolve_unknown"),
    (":once ID", "approval.respond"),
    (":deny ID", "approval.respond"),
    (":rewind TURN_ID|0", "session.rewind.preview"),
    (":confirm", "session.mutate"),
    (":complete [prefix]", "command.complete"),
    (":help", "rpc.discover"),
    (":quit", "rpc.discover"),
];

fn render_sessions(mut out: impl Write, page: &Value, more: bool) -> io::Result<()> {
    for row in page["sessions"].as_array().into_iter().flatten() {
        writeln!(
            out,
            "{}  {}",
            single_line(row["id"].as_str().unwrap_or_default()),
            single_line(row["title"].as_str().unwrap_or_default())
        )?;
    }
    if more {
        writeln!(
            out,
            "{}",
            Language::detect().select(
                "Use :sessions more for the next page.",
                "输入 :sessions more 查看下一页。",
                "輸入 :sessions more 查看下一頁。"
            )
        )?;
    }
    Ok(())
}

fn render_transcript(mut out: impl Write, snapshot: &Value) -> io::Result<()> {
    for message in snapshot["messages"].as_array().into_iter().flatten() {
        let role = match message["role"].as_str() {
            Some("user") => "user",
            Some("assistant") => "assistant",
            _ => continue,
        };
        let id = message["turn_id"].as_str().unwrap_or_default();
        let text = message["text"].as_str().unwrap_or_default();
        writeln!(out, "{}  {}  {}", single_line(id), role, single_line(text))?;
    }
    if let Some(state) = snapshot["restart"]["state"].as_str() {
        writeln!(out, "Gateway restart: {}", single_line(state))?;
    }
    Ok(())
}

impl<'a> Terminal<'a> {
    async fn open(target: &'a Target, existing: Option<&str>, human: bool) -> Result<Self> {
        let (client, events) = connect(target).await?;
        let inventory = client.request("rpc.discover", json!({})).await?;
        let methods: BTreeSet<String> = serde_json::from_value(inventory["methods"].clone())?;
        let snapshot = match existing {
            Some(id) => resume(&client, id, None, None, false).await?,
            None => {
                client
                    .request(
                        "session.create",
                        json!({"source":"cli","request_id":request_id()}),
                    )
                    .await?
            }
        };
        let session = snapshot["session_id"]
            .as_str()
            .context("Missing owner session ID")?
            .to_owned();
        let cursor = Cursor::from_snapshot(&snapshot)?;
        let mut terminal = Self {
            target,
            client,
            events,
            session,
            cursor,
            session_cursor: None,
            methods,
            approvals: BTreeMap::new(),
            unknown: BTreeMap::new(),
            rewind: None,
            human,
            listening: true,
        };
        terminal.snapshot(snapshot)?;
        Ok(terminal)
    }

    fn hint(&self) {
        if self.human {
            eprintln!(
                "{}",
                Language::detect().select(
                    "Type a message, :help for commands or :quit to detach.",
                    "输入消息，输入 :help 查看命令或输入 :quit 断开连接。",
                    "輸入訊息，輸入 :help 查看命令或輸入 :quit 中斷連線。"
                )
            );
        }
    }

    fn show(&self, kind: &str, payload: Value) -> Result<()> {
        self.output(&json!({"type":kind,"session_id":self.session,"payload":payload}))
    }

    fn output(&self, value: &Value) -> Result<()> {
        if !self.human {
            return write_line(value);
        }
        let kind = value["type"].as_str().unwrap_or_default();
        let detail = &value["payload"];
        let mut out = io::stdout().lock();
        match kind {
            "session.resume" => {
                writeln!(
                    out,
                    "\n{}  {}",
                    single_line(&self.session),
                    single_line(detail["info"]["title"].as_str().unwrap_or_default())
                )?;
                render_transcript(&mut out, detail)?;
                for pending in detail["pending"].as_array().into_iter().flatten() {
                    writeln!(out, "{}  {}", pending["admission_id"], pending["status"])?;
                }
                for prompt in detail["prompts"].as_array().into_iter().flatten() {
                    writeln!(
                        out,
                        "approval.request  {}",
                        single_line(&prompt.to_string())
                    )?;
                }
            }
            "message.delta" => write!(
                out,
                "{}",
                single_line(detail["text"].as_str().unwrap_or_default())
            )?,
            "message.complete" => writeln!(out, "\n{}", detail["status"])?,
            "prompt.accepted" => writeln!(out, "{}  {}", detail["admission_id"], detail["status"])?,
            "session.list" => render_sessions(&mut out, detail, self.session_cursor.is_some())?,
            "chat.help" | "command.complete" => {
                for control in detail["controls"].as_array().into_iter().flatten() {
                    writeln!(out, "{}", control.as_str().unwrap_or_default())?;
                }
                for item in detail["items"].as_array().into_iter().flatten() {
                    writeln!(
                        out,
                        "{}  {}",
                        single_line(item["text"].as_str().unwrap_or_default()),
                        single_line(item["description"].as_str().unwrap_or_default())
                    )?;
                }
            }
            "session.info" | "session.usage" | "session.title" | "session.context" => {}
            _ => writeln!(
                out,
                "{}  {}",
                single_line(kind),
                single_line(&detail.to_string())
            )?,
        }
        out.flush()?;
        Ok(())
    }

    fn remember(&mut self, prompt: &Value) {
        if let (Some(id), Some(generation)) = (
            prompt["prompt_id"].as_str(),
            prompt["execution_generation"].as_u64(),
        ) {
            self.approvals.insert(id.to_owned(), generation);
        }
    }

    fn snapshot(&mut self, mut snapshot: Value) -> Result<()> {
        self.cursor = Cursor::from_snapshot(&snapshot)?;
        self.approvals.clear();
        self.rewind = None;
        for prompt in snapshot["prompts"].as_array().into_iter().flatten() {
            self.remember(prompt)
        }
        // Only an admission this snapshot reports as unknown, at its own
        // execution generation, may be resolved.
        self.unknown = snapshot["pending"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|pending| pending["status"] == "unknown")
            .filter_map(|pending| {
                Some((
                    pending["admission_id"].as_str()?.to_owned(),
                    pending["execution_generation"].as_u64()?,
                ))
            })
            .collect();
        self.target.write_resume(&self.session, &mut snapshot, |payload| {
            self.output(&json!({"type":"session.resume","session_id":self.session,
                "seq":self.cursor.seq,"replay_epoch":self.cursor.epoch,"payload":payload}))
        })
    }

    async fn replace(&mut self, session: Option<&str>) -> Result<()> {
        let new = Self::open(self.target, session, self.human).await?;
        self.client.close();
        *self = new;
        Ok(())
    }

    async fn refresh(&mut self) -> Result<()> {
        let snapshot = resume(&self.client, &self.session, None, None, false).await?;
        self.snapshot(snapshot)
    }

    async fn event(&mut self, message: Result<ClientMessage, RecvError>) -> Result<()> {
        let event = match message {
            Ok(ClientMessage::Event(event)) => event,
            Ok(ClientMessage::State(ConnectionState::Closed | ConnectionState::Error))
            | Err(RecvError::Closed) => {
                self.listening = false;
                self.session_cursor = None;
                self.approvals.clear();
                self.unknown.clear();
                self.rewind = None;
                return self.show("chat.disconnected", json!({"command":":reconnect"}));
            }
            Err(RecvError::Lagged(_)) => return self.refresh().await,
            _ => return Ok(()),
        };
        let kind = event["type"].as_str().unwrap_or_default();
        if kind == "teams.membership.withdrawn" {
            bail!("Membership was withdrawn")
        }
        if kind == "teams.policy.changed" {
            return self.refresh().await;
        }
        if event["session_id"] != self.session {
            return Ok(());
        }
        if kind == "session.replay_gap" {
            return self.refresh().await;
        }
        let Some(seq) = event["seq"].as_u64() else {
            return Ok(());
        };
        if event["replay_epoch"] != self.cursor.epoch {
            return self.refresh().await;
        }
        if seq <= self.cursor.seq {
            return Ok(());
        }
        if seq != self.cursor.seq.saturating_add(1) {
            return self.refresh().await;
        }
        self.cursor.seq = seq;
        match kind {
            "approval.request" => self.remember(&event["payload"]),
            "approval.settled" => {
                if let Some(id) = event["payload"]["prompt_id"].as_str() {
                    self.approvals.remove(id);
                }
            }
            "approval.cancelled" => {
                for id in event["payload"]["request_ids"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    self.approvals.remove(id);
                }
            }
            "message.complete" => self.approvals.clear(),
            _ => {}
        }
        self.output(&event)
    }

    async fn request(&self, method: &str, mut parameters: Value) -> Result<Value> {
        ensure!(
            self.methods.contains(method),
            "The owner does not advertise {method}"
        );
        parameters["session_id"] = json!(self.session);
        Ok(self.client.request(method, parameters).await?)
    }

    async fn help(&self, prefix: &str, all: bool) -> Result<()> {
        let mut result = if self.methods.contains("command.complete") {
            self.request("command.complete", json!({"prefix":prefix}))
                .await?
        } else {
            json!({"items":[]})
        };
        if all {
            result["controls"] = json!(
                CONTROLS
                    .iter()
                    .filter(|(_, method)| self.methods.contains(*method))
                    .map(|(name, _)| *name)
                    .collect::<Vec<_>>()
            );
            self.show("chat.help", result)
        } else {
            self.show("command.complete", result)
        }
    }

    async fn answer(&mut self, id: &str, choice: &str) -> Result<()> {
        let generation = self
            .approvals
            .remove(id)
            .context("Use a current approval ID from :status")?;
        let params = json!({"prompt_id":id,"execution_generation":generation,"choice":choice});
        let result = self.request("approval.respond", params).await?;
        self.show("approval.respond",json!({"prompt_id":id,"execution_generation":generation,"choice":choice,"result":result}))
    }

    async fn cancel(&mut self, id: &str) -> Result<()> {
        let reply = self
            .request("prompt.cancel", json!({"admission_id":id}))
            .await?;
        self.show("prompt.cancel", reply)
    }

    async fn resolve(&mut self, id: &str) -> Result<()> {
        ensure!(!id.is_empty(), MISSING_ARGUMENT);
        let generation = *self
            .unknown
            .get(id)
            .context("Use an unknown admission ID from :status")?;
        let params = json!({"admission_id":id,"execution_generation":generation});
        let result = self.request("prompt.resolve_unknown", params).await?;
        // The execution is settled now, even if the refresh below fails.
        self.unknown.clear();
        self.show("prompt.resolve_unknown", result)?;
        self.refresh().await
    }

    async fn preview(&mut self, turn: &str) -> Result<()> {
        self.rewind = None;
        ensure!(
            !turn.is_empty(),
            "Specify a turn ID or 0 to remove all turns"
        );
        let payload = if turn == "0" {
            json!({"keep_turns":0})
        } else {
            json!({"through_turn_id":turn})
        };
        let preview = self
            .request("session.rewind.preview", payload.clone())
            .await?;
        ensure!(
            preview["session_id"] == self.session,
            "Preview belongs to a different session"
        );
        let request = rewind_request(&preview, payload)?;
        self.show("session.rewind.preview", preview)?;
        self.rewind = Some(request);
        Ok(())
    }

    async fn execute(&mut self, line: &str) -> Result<()> {
        let trimmed = line.trim_start();
        if trimmed.is_empty() {
            return Ok(());
        }
        if trimmed.starts_with(':') {
            return self.control(trimmed).await;
        }
        if trimmed.starts_with('/') {
            let reply = self
                .request("slash.exec", json!({"command":trimmed}))
                .await?;
            return self.show("slash.exec", reply);
        }
        let accepted = self
            .request(
                "prompt.submit",
                json!({"submission_id":request_id(),"text":line}),
            )
            .await?;
        self.output(&json!({"type":"prompt.accepted","session_id":self.session,"admission_id":accepted["admission_id"],"payload":accepted}))
    }

    async fn list_sessions(&mut self, arg: &str) -> Result<()> {
        let more = match arg.trim_end() {
            "" => false,
            "more" => true,
            _ => bail!("Use :sessions or :sessions more"),
        };
        ensure!(
            self.methods.contains("session.list"),
            "Session listing is unavailable"
        );
        let mut params = json!({"scope":"stored"});
        let previous = self.session_cursor.take().filter(|_| more);
        if more {
            params["cursor"] = json!(previous.as_deref().context("No next page. Use :sessions to start again")?);
        }
        let page = self.client.request("session.list", params).await?;
        self.session_cursor = page["next_cursor"]
            .as_str()
            .filter(|cursor| !cursor.trim().is_empty() && Some(*cursor) != previous.as_deref())
            .map(str::to_owned);
        self.show("session.list", page)
    }

    async fn control(&mut self, line: &str) -> Result<()> {
        let (cmd, arg) = line
            .split_once(char::is_whitespace)
            .map_or((line, ""), |(cmd, arg)| (cmd, arg.trim_start()));
        match cmd {
            ":reconnect" | ":new" if arg.is_empty() => {
                let session = (cmd == ":reconnect").then(|| self.session.clone());
                self.replace(session.as_deref()).await
            }
            ":attach" if !arg.trim().is_empty() => self.replace(Some(arg.trim())).await,
            ":status" if arg.is_empty() => self.refresh().await,
            ":sessions" => self.list_sessions(arg).await,
            ":help" if arg.is_empty() => self.help("", true).await,
            ":complete" => self.help(arg, false).await,
            ":once" | ":deny" => self.answer(arg.trim(), &cmd[1..]).await,
            ":cancel" if !arg.trim().is_empty() => self.cancel(arg.trim()).await,
            ":resolve" => self.resolve(arg.trim()).await,
            ":branch" => {
                let reply = self
                    .request(
                        "session.branch",
                        json!({"name":arg.trim(),"idempotency_key":request_id()}),
                    )
                    .await?;
                let child = reply["session_id"]
                    .as_str()
                    .context("Missing branch session ID")?;
                self.show(
                    "session.branch",
                    json!({"session_id":child,"parent":self.session}),
                )?;
                self.replace(Some(child)).await
            }
            ":rewind" => self.preview(arg.trim()).await,
            ":confirm" if arg.is_empty() => {
                let request = self
                    .rewind
                    .take()
                    .context("Use :rewind to preview this session first")?;
                let result = self.request("session.mutate", request).await?;
                self.show("session.mutate", result)?;
                self.refresh().await
            }
            _ => bail!(MISSING_ARGUMENT),
        }
    }
}

fn rewind_request(preview: &Value, payload: Value) -> Result<Value> {
    Ok(
        json!({"operation":"rewind","request_id":request_id(),"payload":payload,
        "expected_revision":preview["revision"].as_u64().context("Missing preview revision")?,
        "expected_generation":preview["execution_generation"].as_u64().context("Missing preview generation")?,
        "expected_authority_epoch":preview["authority_epoch"].as_u64().context("Missing preview epoch")?}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_lines_always_preserve_a_whole_utf8_message() {
        let mut input =
            io::Cursor::new(format!("你好\r\n\n{}\nlast", "a".repeat(MAX_PROMPT_BYTES)));
        assert_eq!(next_line(&mut input).unwrap().as_deref(), Some("你好"));
        assert_eq!(next_line(&mut input).unwrap().as_deref(), Some(""));
        assert_eq!(
            next_line(&mut input).unwrap().unwrap().len(),
            MAX_PROMPT_BYTES
        );
        assert_eq!(next_line(&mut input).unwrap().as_deref(), Some("last"));
        assert!(next_line(&mut input).unwrap().is_none());
        assert!(next_line(&mut io::Cursor::new(vec![b'x'; MAX_PROMPT_BYTES + 1])).is_err());
        assert!(next_line(&mut io::Cursor::new(vec![0xff])).is_err());
    }

    #[test]
    fn one_shot_stdin_rejects_interactive_empty_invalid_or_oversized_input() {
        assert!(read_prompt("ok".as_bytes(), true).is_err());
        for invalid in [
            vec![],
            vec![b' '],
            vec![0xff],
            vec![b'x'; MAX_PROMPT_BYTES + 1],
        ] {
            assert!(read_prompt(invalid.as_slice(), false).is_err());
        }
        let full = "x".repeat(MAX_PROMPT_BYTES);
        assert_eq!(read_prompt(full.as_bytes(), false).unwrap(), full);
        assert_eq!(
            read_prompt("一\n二\n".as_bytes(), false).unwrap(),
            "一\n二\n"
        );
    }

    #[test]
    fn a_transcript_prints_the_owner_turn_keys_and_neutralizes_terminal_instructions() {
        let snapshot = json!({"messages":[
            {"turn_id":"id-1","role":"user","text":"first\nline"},
            {"turn_id":"id-1","role":"tool","text":"hidden"},
            {"turn_id":"id-2","role":"assistant","text":"你好\u{1b}[2J\u{202e}\u{2066}\u{2028}end"}
        ]});
        let mut rendered = Vec::new();
        render_transcript(&mut rendered, &snapshot).unwrap();
        assert_eq!(
            String::from_utf8(rendered).unwrap(),
            "id-1  user  first line\nid-2  assistant  你好 [2J   end\n"
        );
    }

    #[test]
    fn a_rewind_request_requires_all_preview_fences() {
        let preview = json!({"revision":7,"execution_generation":12,"authority_epoch":99});
        let payload = json!({"through_turn_id":"id-1"});
        let request = rewind_request(&preview, payload.clone()).unwrap();
        assert_eq!(request["expected_revision"], 7);
        assert_eq!(request["expected_generation"], 12);
        assert_eq!(request["expected_authority_epoch"], 99);
        assert_eq!(request["payload"], payload);
        assert!(request["request_id"].is_string());
        for key in ["revision", "execution_generation", "authority_epoch"] {
            let mut bad = preview.clone();
            bad[key] = Value::Null;
            assert!(rewind_request(&bad, payload.clone()).is_err());
        }
    }

    #[test]
    fn interactive_attaches_only_an_explicit_id() {
        assert_eq!(selected(&[]).unwrap(), None);
        assert_eq!(
            selected(&["--session".into(), "saved".into()]).unwrap(),
            Some("saved")
        );
        for args in [
            vec!["--session"],
            vec!["--session", " "],
            vec!["--title", "unrelated"],
            vec!["--resume"],
        ] {
            assert!(selected(&args.into_iter().map(str::to_owned).collect::<Vec<_>>()).is_err());
        }
    }
}
