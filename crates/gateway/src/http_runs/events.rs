//! Pull projections from the admission ledger only as the HTTP client reads.
//! There is no per-connection background task or independent event history.
use super::*;
use axum::response::sse::{Event as Frame, KeepAlive, Sse};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use std::convert::Infallible;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Watch {
    profile: Option<String>,
    cursor: Option<String>,
}

#[derive(Default, Deserialize, Serialize)]
struct Cursor {
    epoch: Option<String>,
    sequence: u64,
    terminal: bool,
}

fn encode(run_id: &str, epoch: &str, sequence: u64, terminal: bool) -> String {
    let value = json!([
        run_id,
        Cursor {
            epoch: Some(epoch.to_owned()),
            sequence,
            terminal
        }
    ]);
    URL_SAFE_NO_PAD.encode(value.to_string())
}

fn position(
    headers: &HeaderMap,
    query: Watch,
    run: &Run,
    shared: &Shared,
) -> Result<Cursor, Response> {
    let mut values = headers.get_all("last-event-id").iter();
    let header = values
        .next()
        .map(|v| v.to_str().map_err(|_| invalid("Invalid Last-Event-ID")))
        .transpose()?;
    if values.next().is_some() || (header.is_some() && query.cursor.is_some()) {
        return Err(invalid("Supply just one Last-Event-ID or cursor"));
    }
    let Some(raw) = header.or(query.cursor.as_deref()) else {
        return Ok(Cursor::default());
    };
    let (id, cursor): (String, Cursor) = (raw.len() <= 2048)
        .then(|| URL_SAFE_NO_PAD.decode(raw).ok())
        .flatten()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .ok_or_else(|| invalid("Invalid run cursor"))?;
    if !run.matches_id(shared, &id) || cursor.epoch.as_deref().is_none_or(str::is_empty) {
        return Err(invalid("Use a cursor from this run"));
    }
    Ok(cursor)
}

pub(super) async fn native(
    RunAccess(access): RunAccess,
    State(shared): State<Arc<Shared>>,
    headers: HeaderMap,
    path: Result<Path<(String, String)>, PathRejection>,
    q: Result<Query<Watch>, QueryRejection>,
) -> Result<Response, Response> {
    let (session, admission) = route_path(path)?;
    watch(
        shared,
        access,
        Run { session, admission },
        headers,
        query(q)?,
    )
    .await
}

pub(super) async fn watch(
    shared: Arc<Shared>,
    access: auth::Access,
    run: Run,
    headers: HeaderMap,
    query: Watch,
) -> Result<Response, Response> {
    check_profile(&shared, query.profile.as_deref())?;
    let cursor = position(&headers, query, &run, &shared)?;
    let run_id = run.id(&shared);
    let first = run
        .snapshot(&shared, cursor.sequence, cursor.epoch.as_deref())
        .await
        .map_err(|e| result(Err(e), StatusCode::OK, &access))?;
    if access.inactive() {
        return Err(failure(
            StatusCode::UNAUTHORIZED,
            4403,
            "unauthenticated",
            "Access expired",
        ));
    }
    if cursor.terminal && first["receipt"]["status"] == "terminal" {
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    let mut state = Stream {
        shared,
        access,
        run,
        run_id,
        cursor,
        frames: VecDeque::new(),
        finished: false,
        recovery_reported: false,
    };
    state.enqueue(first);
    let stream = futures_util::stream::unfold(state, |mut state| async move {
        state
            .next()
            .await
            .map(|frame| (Ok::<_, Infallible>(frame), state))
    });
    let mut response = Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store, no-transform"),
    );
    response
        .headers_mut()
        .insert("x-accel-buffering", header::HeaderValue::from_static("no"));
    Ok(response)
}

struct Stream {
    shared: Arc<Shared>,
    access: auth::Access,
    run: Run,
    run_id: String,
    cursor: Cursor,
    frames: VecDeque<Frame>,
    finished: bool,
    recovery_reported: bool,
}

fn wire_event(shared: &Shared, kind: &str, mut event: Value) -> Value {
    match kind {
        "tool.started" | "tool.completed" => {
            return run_projection::tool_update(shared, kind, &event);
        }
        "message.delta" => {
            event["delta"] = event["payload"]["text"].clone();
        }
        "message.interim" => {
            event["text"] = event["payload"]["text"].clone();
            event["already_streamed"] = event["payload"]["already_streamed"].clone();
        }
        "approval.request" => {
            event["request_id"] = event["payload"]["prompt_id"].clone();
        }
        "clarify.request" => {
            event["request_id"] = event["payload"]["request_id"].clone();
        }
        _ => {}
    }
    event
}

impl Stream {
    fn push(&mut self, kind: &str, seq: u64, terminal: bool, mut value: Value) {
        let epoch = self.cursor.epoch.as_deref().unwrap_or_default();
        let cursor = encode(&self.run_id, epoch, seq, terminal);
        value["type"] = json!(kind);
        value["run_id"] = json!(self.run_id);
        self.frames.push_back(
            Frame::default()
                .id(cursor)
                .event(kind)
                .data(value.to_string()),
        );
    }

    fn enqueue(&mut self, mut snapshot: Value) {
        let seq = snapshot["latest_seq"].as_u64().unwrap_or(0);
        self.cursor.epoch = snapshot["replay_epoch"].as_str().map(str::to_owned);
        self.cursor.sequence = seq;
        let status = public::status(&snapshot);
        let end = public::end_event(status);
        let events = snapshot["events"].take();
        if status == "unknown" {
            if !self.recovery_reported {
                self.push(
                    "run.snapshot",
                    seq,
                    false,
                    public::view(&self.run_id, snapshot),
                );
                self.recovery_reported = true;
            }
            return;
        }
        if snapshot["snapshot_required"] == true && end.is_none() {
            self.push(
                "run.snapshot",
                seq,
                false,
                public::view(&self.run_id, snapshot),
            );
            return;
        }
        if let Value::Array(events) = events {
            for event in events {
                let Some(sequence) = event["seq"].as_u64() else {
                    continue;
                };
                let kind = match event["type"].as_str() {
                    Some("message.start") => "run.started",
                    Some("message.complete") => continue,
                    Some("tool.start") => "tool.started",
                    Some("tool.complete") => "tool.completed",
                    Some(other) => other,
                    None => continue,
                }
                .to_owned();
                let data = wire_event(&self.shared, &kind, event);
                self.push(&kind, sequence, false, data);
            }
        }
        if let Some(kind) = end {
            self.finished = true;
            let terminal = snapshot["receipt"]["status"] == "terminal";
            self.push(kind, seq, terminal, public::view(&self.run_id, snapshot));
        }
    }

    async fn next(&mut self) -> Option<Frame> {
        loop {
            if self.access.inactive() || self.shared.shutdown.is_cancelled() {
                return None;
            }
            if let Some(frame) = self.frames.pop_front() {
                return Some(frame);
            }
            if self.finished {
                return None;
            }
            tokio::select! {
                _=self.shared.shutdown.cancelled()=>return None,
                _=tokio::time::sleep(Duration::from_millis(200))=>{}
            }
            if self.access.inactive() {
                return None;
            }
            match self
                .run
                .snapshot(
                    &self.shared,
                    self.cursor.sequence,
                    self.cursor.epoch.as_deref(),
                )
                .await
            {
                Ok(value) => self.enqueue(value),
                Err(error) => {
                    self.finished = true;
                    if self.access.inactive() {
                        return None;
                    }
                    return Some(Frame::default().event("run.unavailable")
                        .data(json!({"type":"run.unavailable","run_id":self.run_id,"error":error.value()}).to_string()));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::run_projection::tool_event;
    use super::*;

    #[test]
    fn public_tool_previews_hide_credentials_and_bound_utf8_without_losing_failure_status() {
        let protected = "private-test-credential";
        let data = format!("{protected}{}", "界".repeat(600));
        for result in [
            json!({"exit_code":1,"stderr":data}),
            json!(json!({"error":data}).to_string()),
            json!(format!("BLOCKED: {data}")),
            json!({"success":false,"output":data}),
        ] {
            let event = json!({"payload":{"result":result,"result_text":data}});
            let row = tool_event("tool.completed", &event, &[protected]);
            assert_eq!(row["error"], true);
            assert_eq!(row["preview"].as_str().unwrap().chars().count(), 500);
            assert!(!row.to_string().contains(protected));
            assert!(row.get("payload").is_none());
        }
        let event = json!({"payload":{"name":"terminal","args":{"key":protected},"result":{"error":false,"exit_code":0}}});
        assert!(
            !tool_event("tool.started", &event, &[protected])
                .to_string()
                .contains(protected)
        );
        assert_eq!(tool_event("tool.completed", &event, &[])["error"], false);
    }
}
