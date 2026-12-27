//! Admit one bounded signal-cli event at a time. A failed commit ends the consumer;
//! reopening the link then resumes at the gateway's last durable event ID.
use super::*;
use crate::intake::{LinkedDevice, SignalIntakeEvent, parse_envelope};
use mercury_gateway_core::messaging::{Advance, AttachmentRef, Ingress};
use std::collections::HashSet;

pub struct Incoming<'a> {
    local: LinkedDevice<'a>,
    ingress: Ingress,
    stream: String,
    committed: watch::Sender<Option<String>>,
    chunks: mpsc::Receiver<Received>,
}

impl Link {
    /// Open the verified device's only stream with its native receive checkpoint.
    /// Keep the returned link for status and repair while running the consumer.
    pub async fn intake<'a>(
        device: Device,
        local: LinkedDevice<'a>,
        ingress: Ingress,
    ) -> Result<(Self, Incoming<'a>)> {
        let (worker, incoming) = Incoming::prepare(device, local, ingress, TIMING).await?;
        Ok((Self::spawn(worker), incoming))
    }
}

impl<'a> Incoming<'a> {
    pub(super) async fn prepare(
        device: Device,
        local: LinkedDevice<'a>,
        ingress: Ingress,
        timing: Timing,
    ) -> Result<(Worker, Self)> {
        ensure!(
            device.aci == local.aci && local.device != 0,
            "Signal device mismatch"
        );
        let stream = format!("receive:{}:{}:{}", device.endpoint, local.aci, local.device);
        let previous = ingress.checkpoint(stream.clone()).await?;
        let (committed, cursor) = watch::channel(previous);
        let (sink, chunks) = mpsc::channel(1);
        Ok((
            Worker::new(device, sink, timing, cursor)?,
            Incoming {
                local,
                ingress,
                stream,
                committed,
                chunks,
            },
        ))
    }
}

impl Incoming<'_> {
    /// Use the current outbox timestamps for echo suppression. The caller stages attachments
    /// through the existing gateway media grant for this exact event.
    pub async fn run(
        self,
        echoes: impl Fn() -> HashSet<i64>,
        stage: impl AsyncFnMut(&SignalIntakeEvent) -> Result<Vec<(String, AttachmentRef)>>,
    ) -> Result<()> {
        self.run_matching(None, |_| true, echoes, stage).await
    }

    pub(super) async fn run_matching(
        mut self,
        daemon: Option<&Daemon>,
        include: impl Fn(&SignalIntakeEvent) -> bool,
        echoes: impl Fn() -> HashSet<i64>,
        mut stage: impl AsyncFnMut(&SignalIntakeEvent) -> Result<Vec<(String, AttachmentRef)>>,
    ) -> Result<()> {
        let mut frame = Frame::default();
        while let Some(chunk) = self.chunks.recv().await {
            match chunk {
                Received::Opened => frame = Frame::default(),
                Received::Bytes(bytes) => {
                    for byte in bytes {
                        let Some((id, data)) = frame.push(byte)? else {
                            continue;
                        };
                        let event = self
                            .event(&id, &data, &echoes(), daemon)
                            .await?
                            .filter(&include);
                        let advance = self.position(&id).await?;
                        let committed = advance.checkpoint.clone();
                        if let Some(event) = event {
                            let files = if event.attachments.is_empty() {
                                vec![]
                            } else {
                                stage(&event).await?
                            };
                            event.submit(&self.ingress, files, Some(advance)).await?;
                        } else {
                            self.ingress.submit(vec![], Some(advance)).await?;
                        }
                        self.committed.send_replace(Some(committed));
                    }
                }
            }
        }
        Ok(())
    }

    async fn position(&self, id: &str) -> Result<Advance> {
        let (instance, next) = sequence(id).context("Invalid Signal event ID")?;
        let mut previous = self.committed.borrow().clone();
        let mut checkpoint = id.to_owned();
        if let Some(prior) = &previous {
            let (before, last) = sequence(prior).context("Invalid Signal checkpoint")?;
            if instance != before {
                self.ingress.report_gap()?;
            } else if next <= last {
                // Reused cursors cannot identify logical messages. Submit for native
                // deduplication but never move the replay position backwards.
                checkpoint.clone_from(prior);
            }
        } else {
            // Without a Last-Event-ID signal-cli sends only new events. Persist the
            // predecessor so the very first event can also be retried after failure.
            let anchor = format!("{instance}-{}", next - 1);
            self.ingress
                .submit(
                    vec![],
                    Some(Advance {
                        stream: self.stream.clone(),
                        previous: None,
                        checkpoint: anchor.clone(),
                    }),
                )
                .await?;
            self.committed.send_replace(Some(anchor.clone()));
            previous = Some(anchor);
        }
        Ok(Advance {
            stream: self.stream.clone(),
            previous,
            checkpoint,
        })
    }

    async fn event(
        &self,
        id: &str,
        data: &str,
        echoes: &HashSet<i64>,
        daemon: Option<&Daemon>,
    ) -> Result<Option<SignalIntakeEvent>> {
        let value: Value = serde_json::from_str(data).context("Malformed Signal event")?;
        let account = value["account"]
            .as_str()
            .context("Missing Signal account")?;
        // The number may change even on an open stream. Never authenticate a
        // phone-labelled event with a previously observed number.
        let local = if let Some(daemon) = daemon
            && account.starts_with('+')
        {
            let Ok(current) = daemon.current_number().await else {
                // Keep this frame replayable if the first account check failed.
                self.position(id).await?;
                anyhow::bail!("Signal account unavailable");
            };
            if current != account {
                self.ingress.report_gap()?;
                return Ok(None);
            }
            LinkedDevice {
                number: Some(account),
                ..self.local
            }
        } else {
            self.local
        };
        ensure!(
            Uuid::parse_str(account).ok() == Some(local.aci)
                || (account.starts_with('+') && local.number == Some(account)),
            "Signal account mismatch"
        );
        if !value["exception"].is_null() {
            self.ingress.report_gap()?;
            return Ok(None);
        }
        ensure!(value["envelope"].is_object(), "Invalid Signal envelope");
        Ok(parse_envelope(local, echoes, &value))
    }
}

fn sequence(id: &str) -> Option<(u64, u64)> {
    let (start, seq) = id.split_once('-')?;
    Some((start.parse().ok()?, seq.parse().ok()?))
}

#[derive(Default)]
struct Frame {
    bytes: Vec<u8>,
    line_start: usize,
}

impl Frame {
    fn push(&mut self, byte: u8) -> Result<Option<(String, String)>> {
        ensure!(self.bytes.len() < 1024 * 1024, "Signal event too large");
        self.bytes.push(byte);
        if byte != b'\n' {
            return Ok(None);
        }
        let line = &self.bytes[self.line_start..];
        if line.starts_with(b":") {
            self.bytes.truncate(self.line_start);
            return Ok(None);
        }
        if line != b"\n" && line != b"\r\n" {
            self.line_start = self.bytes.len();
            return Ok(None);
        }
        let raw = std::mem::take(self);
        let mut event = "";
        let mut id = "";
        let mut data = String::new();
        for line in std::str::from_utf8(&raw.bytes)?.lines() {
            let Some((key, text)) = line.split_once(':') else {
                continue;
            };
            let value = text.strip_prefix(' ').unwrap_or(text);
            match key {
                "event" => event = value,
                "id" => id = value,
                "data" => {
                    data.push_str(value);
                    data.push('\n');
                }
                _ => {}
            }
        }
        if event != "receive" {
            return Ok(None);
        }
        ensure!(
            sequence(id).is_some_and(|(_, seq)| seq > 0),
            "Invalid Signal event ID"
        );
        Ok(Some((id.to_owned(), data)))
    }
}
