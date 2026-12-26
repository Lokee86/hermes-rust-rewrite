use super::Selection;
use anyhow::{Context, Result, ensure};
use mercury_engine::{CancellationToken, settings::ProfileSettings};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::{io::Write, path::Path, time::Duration};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    time::timeout,
};

const CLIENT: &str = "mercury_codex_runtime";
const VERSION: &str = env!("CARGO_PKG_VERSION");
// Empty environments are experimental. Do not assume an older server honors them.
const SUPPORTED: &str = "0.169.0";
const MAX_FRAME: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Outcome {
    Completed,
    Failed,
    Cancelled,
    Unavailable,
}

#[derive(Serialize)]
pub(super) struct Report {
    client: &'static str,
    client_version: &'static str,
    runtime_version: Option<String>,
    provider: String,
    model: String,
    approval_mode: String,
    action: &'static str,
}

impl Report {
    pub fn new(settings: &ProfileSettings, selection: &Selection) -> Self {
        Self {
            client: CLIENT,
            client_version: VERSION,
            runtime_version: None,
            provider: selection.provider.clone(),
            model: selection.model.clone(),
            approval_mode: settings.approval_mode.clone(),
            action: "none",
        }
    }

    pub fn finish(&self, reason: Outcome, output: &mut impl Write) -> Result<()> {
        writeln!(
            output,
            "{}",
            json!({"event":"finished","reason":reason,"report":self})
        )?;
        Ok(())
    }
}

pub(super) struct Wire<'a, R, W, O> {
    pub reader: R,
    pub writer: W,
    pub settings: &'a ProfileSettings,
    pub output: &'a mut O,
    pub report: &'a mut Report,
    pub turn: Option<(String, String)>,
}

impl<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin, O: Write> Wire<'_, R, W, O> {
    async fn send(&mut self, frame: Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(&frame)?;
        bytes.push(b'\n');
        self.writer.write_all(&bytes).await?;
        self.writer.flush().await?;
        Ok(())
    }

    async fn receive(&mut self) -> Result<(Value, usize)> {
        let mut line = Vec::new();
        let len = (&mut self.reader)
            .take(MAX_FRAME)
            .read_until(b'\n', &mut line)
            .await?;
        ensure!(line.last() == Some(&b'\n'), "Invalid runtime frame");
        let frame: Value = serde_json::from_slice(&line)?;
        if let (Some(id), Some(method)) = (frame.get("id"), frame["method"].as_str()) {
            // Respond promptly even when a request races the turn/start acknowledgement.
            let response = match method {
                "item/permissions/requestApproval" => {
                    json!({"id":id,"result":{"permissions":{},"scope":"turn"}})
                }
                "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
                    json!({"id":id,"result":{"decision":"decline"}})
                }
                _ => {
                    json!({"id":id,"error":{"code":-32601,"message":"Unsupported runtime request"}})
                }
            };
            self.send(response).await?;
        }
        Ok((frame, len))
    }

    /// This conversation has no action grants. Explain the profile decision without
    /// copying command arguments, file contents or permission requests into the log.
    fn record_decline(&mut self, method: &str) -> Result<()> {
        let tool = match method {
            "item/commandExecution/requestApproval" => "terminal",
            "item/fileChange/requestApproval" => "write_file",
            _ => "unsupported",
        };
        let reason = if tool == "unsupported" {
            "unsupported"
        } else if !self.settings.tool_enabled(tool) {
            "disabled"
        } else if self.settings.needs_approval(tool, true, false) {
            "review_required"
        } else {
            "conversation_only"
        };
        self.report.action = "declined";
        writeln!(
            self.output,
            "{}",
            json!({"event":"decision","tool":tool,"decision":"decline","reason":reason})
        )?;
        self.output.flush()?;
        Ok(())
    }

    async fn call(
        &mut self,
        id: u64,
        method: &str,
        params: Value,
    ) -> Result<(Value, VecDeque<Value>)> {
        self.send(json!({"id":id,"method":method,"params":params}))
            .await?;
        let mut early = VecDeque::new();
        let mut bytes = 0;
        loop {
            let (mut frame, len) = self.receive().await?;
            ensure!(frame.is_object(), "Expected an app-server object");
            if frame.get("method").is_none() && frame["id"] == id {
                ensure!(
                    frame.get("error").is_none() && frame["result"].is_object(),
                    "Runtime request failed"
                );
                return Ok((frame["result"].take(), early));
            }
            // Some servers start streaming before replying. Scope these after learning the turn ID.
            if method == "turn/start" && frame["params"]["threadId"] == params["threadId"] {
                bytes += len;
                ensure!(
                    early.len() < 128 && bytes <= MAX_FRAME as usize,
                    "Too many early events"
                );
                early.push_back(frame);
            }
        }
    }

    async fn open(&mut self, selection: &Selection) -> Result<String> {
        let (init, _) = self.call(1, "initialize", json!({
            "clientInfo":{"name":CLIENT,"version":VERSION}, "capabilities":{"experimentalApi":true}
        })).await?;
        let version = init["userAgent"]
            .as_str()
            .and_then(|ua| ua.split_whitespace().next())
            .and_then(|ua| ua.strip_prefix(CLIENT))
            .and_then(|ua| ua.strip_prefix('/'))
            .filter(|s| s.len() <= 32 && s.bytes().all(|b| b.is_ascii_digit() || b == b'.'))
            .context("Missing app-server version")?;
        self.report.runtime_version = Some(version.into());
        ensure!(version == SUPPORTED, "Unsupported app-server version");
        self.send(json!({"method":"initialized"})).await?;
        let (thread, _) = self.call(2, "thread/start", json!({
            "model":selection.model, "modelProvider":selection.provider, "cwd":selection.project,
            "approvalPolicy":"untrusted", "sandbox":"read-only", "environments":[],
            "ephemeral":true, "allowProviderModelFallback":false
        })).await?;
        ensure!(
            thread["model"] == selection.model
                && thread["modelProvider"] == selection.provider
                && thread["approvalPolicy"] == "untrusted"
                && thread["sandbox"]["type"] == "readOnly"
                && thread["sandbox"]["networkAccess"] == false,
            "Unexpected runtime route or policy"
        );
        let cwd = Path::new(thread["cwd"].as_str().context("Missing runtime project")?);
        ensure!(
            cwd.is_absolute() && cwd.canonicalize()? == selection.project,
            "Unexpected runtime project"
        );
        id(&thread["thread"])
    }

    async fn exchange(&mut self, selection: &Selection, prompt: &str) -> Result<Outcome> {
        let thread = self.open(selection).await?;
        let (started, mut early) = self
            .call(
                3,
                "turn/start",
                json!({
                    "threadId":thread,"environments":[],"input":[{"type":"text","text":prompt}]
                }),
            )
            .await?;
        let turn = id(&started["turn"])?;
        self.turn = Some((thread.clone(), turn.clone()));
        loop {
            let frame = match early.pop_front() {
                Some(frame) => frame,
                None => self.receive().await?.0,
            };
            ensure!(frame.is_object(), "Expected an app-server object");
            let p = &frame["params"];
            if p["threadId"] != thread {
                continue;
            }
            match frame["method"].as_str() {
                Some(method) if frame.get("id").is_some() => {
                    if p["turnId"] == turn {
                        self.record_decline(method)?;
                    }
                }
                Some("item/agentMessage/delta") if p["turnId"] == turn => {
                    let text = p["delta"].as_str().context("Missing message delta")?;
                    writeln!(self.output, "{}", json!({"event":"delta","text":text}))?;
                    self.output.flush()?;
                }
                Some("turn/completed") if p["turn"]["id"] == turn => {
                    return Ok(match p["turn"]["status"].as_str() {
                        Some("completed") if p["turn"]["error"].is_null() => Outcome::Completed,
                        Some("interrupted") => Outcome::Cancelled,
                        _ => Outcome::Failed,
                    });
                }
                _ => {}
            }
        }
    }

    pub async fn converse(
        &mut self,
        selection: &Selection,
        prompt: &str,
        cancel: &CancellationToken,
    ) -> Outcome {
        let outcome = tokio::select! {
            biased;
            _ = cancel.cancelled() => Outcome::Cancelled,
            result = timeout(Duration::from_secs(300), self.exchange(selection, prompt)) => match result {
                Ok(Ok(outcome)) => return outcome,
                _ if self.turn.is_some() => Outcome::Failed,
                _ => Outcome::Unavailable,
            }
        };
        if let Some((thread, turn)) = self.turn.take() {
            let interrupt = json!({"id":4,"method":"turn/interrupt","params":{"threadId":thread,"turnId":turn}});
            let _ = timeout(Duration::from_secs(2), self.send(interrupt)).await;
        }
        outcome
    }
}

fn id(value: &Value) -> Result<String> {
    Ok(value["id"]
        .as_str()
        .filter(|id| !id.is_empty() && id.len() <= 256)
        .context("Missing ID")?
        .into())
}
