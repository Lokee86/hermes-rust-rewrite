mod interactive;

use super::Language;
use super::operator::Target;
use crate::client::{ClientMessage, ConnectionState, DEFAULT_REQUEST_TIMEOUT, GatewayClient};
use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use serde_json::{Value, json};
use std::io::{self, Write};
use tokio::sync::broadcast::{Receiver, error::RecvError};

pub(super) fn help(language: Language) -> String {
    [
        language.select("Usage: ", "用法：", "用法："),
        "mercury-gateway chat [TARGET] [--title TITLE] [--model MODEL] MESSAGE
       mercury-gateway chat [TARGET] --stdin [--session ID]
       mercury-gateway chat [TARGET] --interactive [--session ID]
       mercury-gateway chat [TARGET] --session ID [--expected-route-generation N] MESSAGE
       mercury-gateway chat [TARGET] --session ID --resume [--after N [--epoch E]]
       mercury-gateway chat [TARGET] --session ID --respond PROMPT_ID --generation N --choice once|deny [--after N [--epoch E]]\n\n",
        language.select(
            "Pipe one UTF-8 message to --stdin. In --interactive use :help for owner commands and :quit to detach.\n",
            "使用 --stdin 输入一条 UTF-8 消息。交互模式下，输入 :help 查看网关命令，输入 :quit 断开连接。\n",
            "使用 --stdin 輸入一則 UTF-8 訊息。互動模式下，輸入 :help 查看閘道命令，輸入 :quit 中斷連線。\n",
        ),
        language.select("Target: ", "目标：", "目標："),
        "--data-dir PATH [--profile NAME]",
        language.select(" or ", " 或 ", " 或 "),
        "--url URL [--token-file PATH] [--tls-ca PATH]",
        language.select(".\n", "。\n", "。\n"),
        language.select(
            "Without a target selector, MERCURY_GATEWAY_URL can select a remote owner; --data-dir or --profile selects a local owner.\nUse the route generation from session.handoff or the owner-only session.route, not the approval --generation.\nOutput is JSON Lines. Keep the latest seq and replay_epoch for --resume or --respond.\nDisconnecting does not cancel a turn. Resume never submits a message or decides an approval.",
            "未指定目标时，可通过 MERCURY_GATEWAY_URL 选择远程网关。--data-dir 或 --profile 选择本地网关。\n路由版本号取自 session.handoff 或仅所有者可用的 session.route。请勿将审批用的 --generation 用作路由版本号。\n输出为 JSON Lines。请保留最新的 seq 和 replay_epoch，供 --resume 或 --respond 使用。\n断开连接不会取消当前轮次。恢复连接不会提交消息，也不会作出审批决定。",
            "未指定目標時，可透過 MERCURY_GATEWAY_URL 選擇遠端閘道。--data-dir 或 --profile 選擇本機閘道。\n路由版本號取自 session.handoff 或僅擁有者可用的 session.route。請勿將核准用的 --generation 當成路由版本號。\n輸出為 JSON Lines。請保留最新的 seq 和 replay_epoch，供 --resume 或 --respond 使用。\n中斷連線不會取消目前回合。恢復連線不會送出訊息，也不會作出核准決定。",
        ),
    ].concat()
}

struct Chat {
    session: Option<String>,
    after: Option<u64>,
    epoch: Option<String>,
    action: Action,
}

enum Action {
    Submit {
        text: String,
        title: Option<String>,
        model: Option<String>,
        expected_route_generation: Option<u64>,
    },
    Resume,
    Respond { prompt: String, generation: u64, choice: String },
}

impl Chat {
    fn parse(args: Vec<String>, mut message: Option<String>) -> Result<Option<Self>> {
        let (mut session, mut title, mut model) = (None, None, None);
        let (mut after, mut epoch, mut prompt, mut generation, mut choice) = (None, None, None, None, None);
        let mut expected_route_generation = None;
        let mut resume = false;
        let mut positional = false;
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            let option = match arg.as_str() {
                "--help" | "-h" if !positional => return Ok(None),
                "--" if !positional => {
                    positional = true;
                    continue;
                }
                "--resume" if !positional => {
                    ensure!(!resume, "--resume was supplied more than once");
                    resume = true;
                    continue;
                }
                _ if positional || !arg.starts_with('-') => {
                    ensure!(message.is_none(), "Pass one message, quoted if it contains spaces");
                    message = Some(arg);
                    continue;
                }
                "--session" => &mut session,
                "--title" => &mut title,
                "--model" => &mut model,
                "--after" => &mut after,
                "--epoch" => &mut epoch,
                "--respond" => &mut prompt,
                "--generation" => &mut generation,
                "--expected-route-generation" => &mut expected_route_generation,
                "--choice" => &mut choice,
                _ => bail!("Unknown chat option: {arg}"),
            };
            ensure!(option.is_none(), "{arg} was supplied more than once");
            *option = Some(args.next().filter(|v| !v.trim().is_empty())
                .with_context(|| format!("{arg} requires a value"))?);
        }
        ensure!(epoch.is_none() || after.is_some(), "--epoch requires --after");
        let after = after.map(|s| s.parse::<u64>().context("--after must be a sequence number")).transpose()?;
        ensure!(
            expected_route_generation.is_none() || (session.is_some() && !resume && prompt.is_none()),
            "--expected-route-generation requires submitting a message to an existing --session"
        );
        let action = if resume || prompt.is_some() {
            ensure!(session.is_some(), "--resume and --respond require --session");
            ensure!(message.is_none() && title.is_none() && model.is_none(), "Resume and response do not take a message, title or model");
            if let Some(prompt) = prompt {
                ensure!(!resume, "Use either --resume or --respond");
                let generation = generation.context("--respond requires --generation")?
                    .parse().context("--generation must be an execution generation number")?;
                let choice = choice.filter(|s| matches!(s.as_str(), "once" | "deny"))
                    .context("--respond requires --choice once or --choice deny")?;
                Action::Respond { prompt, generation, choice }
            } else {
                ensure!(generation.is_none() && choice.is_none(), "--generation and --choice require --respond");
                Action::Resume
            }
        } else {
            ensure!(generation.is_none() && choice.is_none(), "--generation and --choice require --respond");
            ensure!(after.is_none(), "--after requires --resume or --respond");
            ensure!(session.is_none() || (title.is_none() && model.is_none()), "--title and --model only apply to a new chat");
            let text = message.filter(|s| !s.trim().is_empty()).context("Pass a message, --resume or --respond")?;
            let expected_route_generation = expected_route_generation
                .map(|s| s.parse::<u64>().context("--expected-route-generation must be a route generation number"))
                .transpose()?;
            Action::Submit { text, title, model, expected_route_generation }
        };
        Ok(Some(Self { session, after, epoch, action }))
    }
}

const INPUT_LIMIT: usize = crate::MAX_PROMPT_BYTES;

fn request_id() -> String {
    crate::new_id()
}

pub(super) async fn run(target: Target, args: Vec<String>) -> Result<()> {
    use io::IsTerminal;
    let mut args = args.into_iter().peekable();
    let mut message = None;
    match args.peek().map(String::as_str) {
        Some("--interactive") => {
            args.next();
            return interactive::run(target, args.collect()).await;
        }
        Some("--stdin") => {
            args.next();
            let input = io::stdin();
            message = Some(interactive::read_prompt(input.lock(), input.is_terminal())?);
        }
        _ => {}
    }
    let Some(chat) = Chat::parse(args.collect(), message)? else {
        println!("{}", help(Language::detect()));
        return Ok(());
    };
    let (client, events) = connect(&target).await?;
    let mut snapshot = if let Some(session) = &chat.session {
        let cursor = chat.after.map(|seq| (seq, chat.epoch.as_deref()));
        let compact = cursor.is_some() || !matches!(chat.action, Action::Resume);
        resume(&client, session, cursor, None, compact).await?
    } else {
        let Action::Submit { title, model, .. } = &chat.action else { unreachable!("validated new chat") };
        client.request("session.create", json!({
            "request_id":request_id(), "source":"cli", "title":title, "model":model,
        })).await.context("session.create")?
    };
    let session = snapshot["session_id"].as_str().context("Missing owner session ID")?.to_owned();
    let mut stream = Stream::new(target, client, events, session, &snapshot)?;
    if matches!(chat.action, Action::Resume) {
        stream.target.write_resume(&stream.session, &mut snapshot, |snapshot| stream.write_snapshot(snapshot))?;
    } else {
        stream.write_snapshot(&mut snapshot)?;
    }

    let follow = match chat.action {
        Action::Submit { text, expected_route_generation, .. } => {
            let mut params = json!({
                "session_id":stream.session, "submission_id":request_id(), "text":text,
            });
            if let Some(generation) = expected_route_generation {
                params["expected_route_generation"] = json!(generation);
            }
            let receipt = stream.client.request("prompt.submit", params).await.context("prompt.submit")?;
            let id = receipt["admission_id"].as_str().context("Missing owner admission ID")?;
            write_line(&json!({
                "type":"prompt.accepted", "session_id":stream.session, "admission_id":id, "payload":receipt,
            }))?;
            (receipt["status"] == "started").then(|| Follow::from_receipt(&receipt, id))
        }
        Action::Resume => snapshot_follow(&snapshot, None),
        Action::Respond { prompt, generation, choice } => {
            let reply = stream.client.request("approval.respond", json!({
                "session_id":stream.session, "prompt_id":prompt, "execution_generation":generation, "choice":choice,
            })).await.context("approval.respond")?;
            write_line(&json!({
                "type":"approval.respond", "session_id":stream.session, "prompt_id":prompt,
                "execution_generation":generation, "choice":choice, "payload":reply,
            }))?;
            snapshot_follow(&snapshot, Some(generation))
        }
    };
    stream.follow(follow.as_ref(), &snapshot).await
}

async fn connect(target: &Target) -> Result<(GatewayClient, Receiver<ClientMessage>)> {
    let client = target.connect().await?;
    let events = client.subscribe();
    Ok((client, events))
}

async fn resume(
    client: &GatewayClient, session: &str, cursor: Option<(u64, Option<&str>)>,
    round: Option<&str>, compact: bool,
) -> Result<Value> {
    let mut snapshot = request_snapshot(client, session, cursor, round, compact).await?;
    if compact && snapshot["snapshot_required"] == true {
        // The owner could not deliver the tail. Only publish the replacement
        // cursor once we have the corresponding transcript and approvals.
        snapshot = request_snapshot(client, session, None, round, false).await?;
        snapshot["snapshot_required"] = json!(true);
        snapshot["truncated"] = json!(true);
    }
    Ok(snapshot)
}

async fn request_snapshot(
    client: &GatewayClient, session: &str, cursor: Option<(u64, Option<&str>)>,
    round: Option<&str>, compact: bool,
) -> Result<Value> {
    let mut params = json!({"session_id":session, "omit_messages":compact});
    if let Some((seq, epoch)) = cursor {
        params["last_sequence"] = json!(seq);
        if let Some(epoch) = epoch {
            params["replay_epoch"] = json!(epoch);
        }
    }
    if let Some(round) = round {
        params["group_round_id"] = json!(round);
    }
    let snapshot = client.request("session.resume", params).await.context("session.resume")?;
    ensure!(snapshot["session_id"].as_str() == Some(session), "Owner returned a different session");
    Ok(snapshot)
}

enum Follow {
    Turn(String),
    Group(String),
}

impl Follow {
    fn from_receipt(receipt: &Value, admission: &str) -> Self {
        match receipt["group_round_id"].as_str() {
            Some(round) => Self::Group(round.to_owned()),
            None => Self::Turn(admission.to_owned()),
        }
    }

    fn round(&self) -> Option<&str> {
        match self {
            Self::Group(id) => Some(id),
            Self::Turn(_) => None,
        }
    }

    fn claim_failure(&self, diagnostic: &Value) -> Option<anyhow::Error> {
        let watched = match self {
            Self::Turn(id) => diagnostic["admission_id"] == id.as_str(),
            Self::Group(id) => diagnostic["group_round_id"] == id.as_str(),
        };
        if !watched || diagnostic["reason"] != "queued_claim_failed" {
            return None;
        }
        Some(match diagnostic["message"].as_str() {
            Some(message) => anyhow::anyhow!(
                "{message}; the admission is still queued. Fix the owner error, then resume without resubmitting."
            ),
            None => anyhow::anyhow!("Missing owner queued-claim error message"),
        })
    }
}

fn active_receipt(snapshot: &Value, generation: Option<u64>) -> Option<&Value> {
    let current = snapshot["execution_generation"].as_u64()?;
    if snapshot["running"] != true || generation.is_some_and(|generation| generation != current) {
        return None;
    }
    snapshot["pending"].as_array()?.iter().find(|receipt| {
        receipt["status"] == "started" && receipt["execution_generation"].as_u64() == Some(current)
    })
}

fn snapshot_follow(snapshot: &Value, generation: Option<u64>) -> Option<Follow> {
    let receipt = active_receipt(snapshot, generation).or_else(|| {
        // Follow the next group child before the owner claims it, or an
        // idle queue head the current snapshot can confirm is blocked.
        let head = snapshot["pending"].as_array()?.first()?;
        let blocked = &snapshot["queued_claim_failure"];
        let failed_head = head["admission_id"].is_string() && head["admission_id"] == blocked["admission_id"];
        let group_child = head["group_round_id"].is_string() && head["group_round_id"] != head["admission_id"];
        (generation.is_none() && snapshot["running"] == false && head["status"] == "queued"
            && (failed_head || group_child)).then_some(head)
    })?;
    let admission = receipt["admission_id"].as_str()?;
    let outcome = &snapshot["group_round"];
    if outcome["group_round_id"].is_string() && outcome["group_round_id"] == receipt["group_round_id"]
        && outcome["status"].as_str().is_some_and(|status| status != "pending")
    {
        // Reactivating a parked member does not reopen its original round.
        return Some(Follow::Turn(admission.to_owned()));
    }
    Some(Follow::from_receipt(receipt, admission))
}

enum Outcome {
    Waiting,
    Blocked(anyhow::Error),
    ReceiptNeeded,
    Known(Result<()>),
}

fn waiting_outcome(follow: Option<&Follow>, snapshot: &Value) -> Outcome {
    follow.and_then(|follow| follow.claim_failure(&snapshot["queued_claim_failure"]))
        .map_or(Outcome::Waiting, Outcome::Blocked)
}

fn pending_receipts(snapshot: &Value) -> impl Iterator<Item = &Value> {
    snapshot["pending"].as_array().into_iter().flatten()
}

fn turn_running(snapshot: &Value, receipt: &Value) -> bool {
    receipt["status"] == "queued" || (receipt["status"] == "started" && snapshot["running"] == true
        && receipt["execution_generation"] == snapshot["execution_generation"])
}

fn turn_outcome(snapshot: &Value, id: &str) -> Outcome {
    if let Some(receipt) = pending_receipts(snapshot).find(|receipt| receipt["admission_id"] == id) {
        if turn_running(snapshot, receipt) {
            Outcome::Waiting
        } else if receipt["status"] == "started" {
            Outcome::Known(Err(anyhow::anyhow!("The owner stopped this turn without a terminal receipt; inspect the session snapshot")))
        } else {
            Outcome::Known(turn_result(&receipt["status"], &receipt["result"]["error"]))
        }
    } else if snapshot["latest_receipt"]["admission_id"] == id {
        Outcome::Known(receipt_result(&snapshot["latest_receipt"]))
    } else {
        // The watched admission may still appear in the retained replay tail.
        // Its outcome remains unknown until that event or an exact receipt.
        Outcome::ReceiptNeeded
    }
}

fn group_may_be_parked(info: &Value, id: &str) -> bool {
    pending_receipts(info).find(|receipt| receipt["group_round_id"] == id)
        .is_some_and(|receipt| receipt["status"] == "parked")
}

fn check_after_event(follow: &Follow, event: &Value) -> bool {
    let kind = &event["type"];
    let admission = &event["admission_id"];
    let payload = &event["payload"];
    match follow {
        Follow::Turn(id) => {
            (kind == "error" && (admission == id.as_str() || admission.is_null()))
                || (kind == "message.complete" && admission.is_null())
                || (kind == "session.info" && payload["pending"].is_array()
                    && !pending_receipts(payload).any(|receipt| receipt["admission_id"] == id.as_str() && turn_running(payload, receipt)))
        }
        Follow::Group(id) => kind == "error" || (kind == "session.info" && group_may_be_parked(payload, id)),
    }
}

struct Cursor {
    seq: u64,
    replay_through: u64,
    epoch: String,
}

impl Cursor {
    fn from_snapshot(snapshot: &Value) -> Result<Self> {
        let head = snapshot["last_sequence"].as_u64().context("Missing owner sequence")?;
        let epoch = snapshot["replay_epoch"].as_str().context("Missing owner replay epoch")?;
        // The snapshot is current, but its replay tail has not been printed yet.
        let seq = snapshot["replay_from_sequence"].as_u64().unwrap_or(head);
        Ok(Self { seq, replay_through: head, epoch: epoch.to_owned() })
    }

    fn replaying(&self) -> bool {
        self.seq < self.replay_through
    }
}

struct Stream {
    target: Target,
    client: GatewayClient,
    events: Receiver<ClientMessage>,
    session: String,
    cursor: Cursor,
}

#[derive(Serialize)]
struct SnapshotLine<'a> {
    r#type: &'static str,
    session_id: &'a str,
    seq: u64,
    replay_epoch: &'a str,
    payload: &'a Value,
}

impl Stream {
    fn new(target: Target, client: GatewayClient, events: Receiver<ClientMessage>, session: String, snapshot: &Value) -> Result<Self> {
        Ok(Self { target, client, events, session, cursor: Cursor::from_snapshot(snapshot)? })
    }

    fn write_snapshot(&self, snapshot: &mut Value) -> Result<()> {
        // Native compact snapshots omit the transcript but still carry the last
        // receipt's result. Keep its outcome and error, not the old reply.
        if snapshot["messages_omitted"] == true
            && let Some(result) = snapshot.pointer_mut("/latest_receipt/result").and_then(Value::as_object_mut)
        {
            result.retain(|key, _| key == "error");
        }
        write_line(&SnapshotLine {
            r#type: "session.resume",
            session_id: &self.session,
            seq: self.cursor.seq,
            replay_epoch: &self.cursor.epoch,
            payload: snapshot,
        })
    }

    async fn recover(&mut self, round: Option<&str>) -> Result<Value> {
        // A still-live owner lane won't replay just because this local receiver lagged.
        // Reattach a fresh socket at the last delivered cursor, without resending a turn or choice.
        self.client.close();
        (self.client, self.events) = connect(&self.target).await?;
        let cursor = Some((self.cursor.seq, Some(self.cursor.epoch.as_str())));
        let mut snapshot = resume(&self.client, &self.session, cursor, round, true).await?;
        self.cursor = Cursor::from_snapshot(&snapshot)?;
        self.write_snapshot(&mut snapshot)?;
        Ok(snapshot)
    }

    async fn exact_turn_result(&self, id: &str) -> Result<()> {
        let receipt = self.client.request("prompt.receipt", json!({
            "session_id":self.session, "admission_id":id, "include_result":true,
        })).await.context("prompt.receipt")?;
        ensure!(receipt["admission_id"] == id && receipt["ref"]["session_id"] == self.session,
            "Owner returned a different admission");
        write_line(&json!({
            "type":"prompt.receipt", "session_id":self.session, "admission_id":id, "payload":receipt,
        }))?;
        receipt_result(&receipt)
    }

    async fn follow(&mut self, follow: Option<&Follow>, snapshot: &Value) -> Result<()> {
        let mut outcome = waiting_outcome(follow, snapshot);
        loop {
            let replaying = self.cursor.replaying();
            if !replaying {
                match outcome {
                    Outcome::Known(result) => return result,
                    Outcome::Blocked(error) => return Err(error),
                    Outcome::ReceiptNeeded => {
                        let Some(Follow::Turn(id)) = follow else { unreachable!("only a turn needs an exact receipt") };
                        return self.exact_turn_result(id).await;
                    }
                    Outcome::Waiting if follow.is_none() => return Ok(()),
                    Outcome::Waiting => {}
                }
            }
            let next = if replaying {
                tokio::time::timeout(DEFAULT_REQUEST_TIMEOUT, self.events.recv()).await
                    .context("Timed out waiting for the owner's replay tail")?
            } else {
                self.events.recv().await
            };
            match next {
                Ok(ClientMessage::Event(event)) => {
                    let kind = &event["type"];
                    if kind == "teams.membership.withdrawn" && event["session_id"].is_null() {
                        bail!("Gateway disconnected: Teams membership was withdrawn");
                    }
                    if kind == "teams.policy.changed" && event["session_id"].is_null() {
                        // The socket survives a scoped withdrawal. Check native
                        // view_session permission without replacing the replay lane.
                        self.client.request("session.status", json!({"session_id":self.session}))
                            .await.context("session.status after Teams policy changed")?;
                        continue;
                    }
                    if event["session_id"].as_str() != Some(&self.session) {
                        continue;
                    }
                    if kind != "session.replay_gap" {
                        let Some(seq) = event["seq"].as_u64() else { continue };
                        let same_epoch = event["replay_epoch"].as_str() == Some(&self.cursor.epoch);
                        if same_epoch && seq <= self.cursor.seq {
                            continue;
                        }
                        if same_epoch && seq == self.cursor.seq + 1 {
                            write_line(&event)?;
                            self.cursor.seq = seq;
                            let payload = &event["payload"];
                            if kind == "error" && payload["reason"] == "queued_claim_failed" {
                                // A replayed attempt may have been retried successfully.
                                // Only live failures or the current snapshot can stop a watch.
                                if !replaying && event["replayed"] != true && matches!(outcome, Outcome::Waiting)
                                    && let Some(error) = follow.and_then(|follow| follow.claim_failure(payload))
                                {
                                    return Err(error);
                                }
                                continue;
                            }
                            match follow {
                                Some(Follow::Group(id)) if kind == "group.round.settled"
                                    && event["payload"]["group_round_id"] == id.as_str() =>
                                {
                                    return group_result(&event["payload"]);
                                }
                                Some(Follow::Turn(id)) if kind == "message.complete"
                                    && event["admission_id"] == id.as_str() =>
                                {
                                    outcome = Outcome::Known(turn_result(&event["payload"]["status"], &event["payload"]["error"]));
                                    continue;
                                }
                                Some(follow) if !replaying && matches!(outcome, Outcome::Waiting)
                                    && check_after_event(follow, &event) => {}
                                _ => continue,
                            }
                        }
                    }
                }
                Err(RecvError::Lagged(_)) => {}
                Ok(ClientMessage::State(ConnectionState::Closed | ConnectionState::Error)) | Err(RecvError::Closed) => {
                    bail!("Gateway disconnected; resume this session from its last cursor");
                }
                _ => continue,
            }
            let snapshot = self.recover(follow.and_then(Follow::round)).await?;
            match follow {
                Some(Follow::Group(id)) => {
                    let group = group_outcome(&snapshot, id)?;
                    outcome = if group["status"] == "pending" {
                        waiting_outcome(follow, &snapshot)
                    } else {
                        Outcome::Known(group_result(group))
                    };
                }
                Some(Follow::Turn(id)) if !matches!(outcome, Outcome::Known(_)) => {
                    outcome = match turn_outcome(&snapshot, id) {
                        Outcome::Waiting => waiting_outcome(follow, &snapshot),
                        observed => observed,
                    };
                }
                _ => {}
            }
        }
    }
}

fn receipt_result(receipt: &Value) -> Result<()> {
    ensure!(receipt["status"] == "terminal", "The owner could not confirm this turn's outcome");
    turn_result(&receipt["outcome"], &receipt["result"]["error"])
}

fn turn_result(status: &Value, error: &Value) -> Result<()> {
    match status.as_str() {
        Some("complete") => Ok(()),
        Some("error") => bail!("{}", error.as_str().unwrap_or("The owner's turn failed")),
        Some("interrupted") => bail!("The owner interrupted this turn"),
        Some("cancelled") => bail!("The owner cancelled this turn"),
        Some("parked") => bail!("The owner parked this turn; inspect the session snapshot"),
        _ => bail!("The owner could not confirm this turn's outcome"),
    }
}

fn group_outcome<'a>(snapshot: &'a Value, round: &str) -> Result<&'a Value> {
    let outcome = &snapshot["group_round"];
    ensure!(outcome["group_round_id"].as_str() == Some(round), "Unknown group round {round} in this session");
    Ok(outcome)
}

fn group_result(outcome: &Value) -> Result<()> {
    let error = &outcome["error"];
    match outcome["status"].as_str() {
        Some("complete") => Ok(()),
        Some("error") => bail!("{}", error.as_str().unwrap_or("The owner's group round failed")),
        Some("interrupted") => bail!("The owner interrupted this group round"),
        Some("cancelled") => bail!("The owner cancelled this group round"),
        Some("parked") => bail!("The owner parked this group round; inspect the session snapshot"),
        _ => bail!("The owner could not confirm this group round's outcome"),
    }
}

fn write_line(value: &impl Serialize) -> Result<()> {
    let mut out = io::stdout().lock();
    serde_json::to_writer(&mut out, value)?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}
