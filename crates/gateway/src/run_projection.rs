use super::{
    CancellationToken, LiveSession, MAX_PROMPT_BYTES, Peer, Principal, Receipt, RpcError,
    RpcResult, Shared, View, auth, live_tool_approvals, lock, new_id, project_event,
    required_string, turn_transcript,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;

/// Only interactive channels and explicit API runs expose an answer path.
/// A scheduled or unattended turn must never wait for an absent client.
pub(super) fn can_clarify(receipt: &Receipt, session: &LiveSession) -> bool {
    if let Some(channel) = &receipt.channel {
        return channel.interactive;
    }
    if receipt.unattended
        || !matches!(receipt.actor, Some(super::EffectActor::Operator { .. }))
        || !receipt
            .input_id
            .as_deref()
            .is_some_and(|id| id.starts_with("api-run:"))
    {
        return false;
    }
    let settings = lock(&session.settings);
    settings.source == "api_server"
        && settings
            .creation_key
            .as_deref()
            .is_some_and(|key| key.starts_with("api-session:"))
}

impl Shared {
    /// A background task can finish after the originating turn. Scope its
    /// notice to that session and never hold the session open on its behalf.
    pub(super) fn background_plan_limit(
        self: &Arc<Self>,
        session: &Arc<LiveSession>,
        hosted: bool,
        restricted: bool,
    ) -> Option<mercury_engine::PlanLimitHandler> {
        if hosted || restricted {
            return None;
        }
        let shared = Arc::downgrade(self);
        let session = Arc::downgrade(session);
        Some(Arc::new(move |limit| {
            let (Some(shared), Some(session)) = (shared.upgrade(), session.upgrade()) else {
                return;
            };
            let id = lock(&session.summary).id.clone();
            let mut view = lock(&session.view);
            shared.emit_scoped_locked(
                &session, &id, &mut view, "session.plan_limit", json!(limit), super::EventScope::Session,
            );
        }))
    }

    pub(super) async fn http_run_snapshot(
        &self,
        session_id: &str,
        admission_id: &str,
        last_sequence: u64,
        replay_epoch: Option<&str>,
    ) -> RpcResult {
        let (snapshot, ()) = self
            .http_run_snapshot_with(
                session_id,
                admission_id,
                last_sequence,
                replay_epoch,
                |_| (),
            )
            .await?;
        Ok(snapshot)
    }

    async fn http_run_snapshot_with<T>(
        &self,
        session_id: &str,
        admission_id: &str,
        last_sequence: u64,
        replay_epoch: Option<&str>,
        observe: impl FnOnce(&mut View) -> T,
    ) -> Result<(Value, T), RpcError> {
        let session = self.session(session_id).await?;
        let provider = self.provider();
        let mut protected: Vec<_> = provider.credential_values().collect();
        protected.push(&self.token);
        let mut view = lock(&session.view);
        let receipt = view
            .authority
            .receipts
            .iter()
            .find(|receipt| receipt.id == admission_id)
            .ok_or_else(|| {
                RpcError::new(4004, "not_found", "Run is unavailable in this session")
            })?;
        let mut snapshot = self.http_run_replay(&view, last_sequence, replay_epoch, admission_id);
        snapshot["receipt"] =
            receipt.value(&self.profile_id, session_id, self.authority_epoch, true);
        snapshot["messages"] = json!([]);
        snapshot["model"] = json!(receipt.model);
        if view.running && view.current_admission.as_deref() == Some(admission_id) {
            let now = chrono::Utc::now().timestamp_millis();
            let approvals =
                live_tool_approvals(&view.approvals).map(|(_, approval)| &approval.payload);
            let clarifications = view
                .clarifications
                .values()
                .filter(|prompt| prompt.expires_ms > now && !prompt.answer.is_closed())
                .map(|prompt| &prompt.payload);
            snapshot["open_requests"] = json!(approvals.chain(clarifications).collect::<Vec<_>>());
            if snapshot["snapshot_required"] == true
                && let Some(index) = receipt.turn_index
                && index < view.history.turns.len()
            {
                let retired: usize = view
                    .authority
                    .transcript_gaps()
                    .range(..=index)
                    .map(|(_, gap)| gap)
                    .sum();
                let preceding_rows: usize = view.history.turns[..index]
                    .iter()
                    .map(|turn| 1 + turn.entries.len())
                    .sum();
                snapshot["messages"] = Value::Array(
                    turn_transcript(
                        &view.history,
                        index,
                        admission_id,
                        Some(receipt),
                        None,
                        retired + preceding_rows,
                        0..1 + view.history.turns[index].entries.len(),
                    )
                    .map(|message| public_message(message, &protected))
                    .collect(),
                );
            }
        }
        // Register the SSE observer under the same lock as its replay cursor.
        let changes = observe(&mut view);
        Ok((snapshot, changes))
    }

    fn http_run_replay(
        &self,
        view: &View,
        cursor: u64,
        replay_epoch: Option<&str>,
        admission_id: &str,
    ) -> Value {
        let truncated = view.replay_requires_snapshot(cursor, replay_epoch);
        let events: Vec<_> = if truncated {
            Vec::new()
        } else {
            view.replay_after(cursor)
                .filter(|event| run_event(event, admission_id))
                .map(|event| project_event(event, true))
                .collect()
        };
        // Keep the native session cursor even when some events belong to another run.
        json!({"count":events.len(),"events":events,"latest_seq":view.sequence,"last_sequence":view.sequence,
            "truncated":truncated,"snapshot_required":truncated,"epoch":self.epoch,"replay_epoch":view.replay_epoch,"open_requests":[]})
    }
}

fn run_event(event: &Value, admission_id: &str) -> bool {
    event["admission_id"] == admission_id
        && matches!(
            event["type"].as_str(),
            Some(
                "message.start"
                    | "message.delta"
                    | "message.interim"
                    | "message.correction"
                    | "message.complete"
                    | "message.warning"
                    | "tool.start"
                    | "tool.complete"
                    | "subagent.progress"
                    | "memory.recall"
                    | "approval.request"
                    | "approval.settled"
                    | "approval.cancelled"
                    | "clarify.request"
                    | "clarify.settled"
            )
        )
}

/// The request cannot set a principal, a local socket grant or the routed method.
pub(super) fn http_peer(shared: &Shared, access: &auth::Access) -> Peer {
    Peer {
        id: new_id(),
        events: Arc::default(),
        stop: CancellationToken::new(),
        canonical: true,
        local_native: false,
        principal: Some(Principal::full(shared.profile_id.clone(), "http".into())),
        allow_unattached: true,
        verified_identity: access.verified_identity().cloned(),
        member: access.member(),
        provider_admin: access.provider_admin(),
    }
}

#[derive(Clone)]
pub(super) struct Run {
    pub(super) session: String,
    pub(super) admission: String,
}

impl Run {
    pub(super) async fn snapshot(
        &self,
        shared: &Shared,
        sequence: u64,
        epoch: Option<&str>,
    ) -> RpcResult {
        shared
            .http_run_snapshot(&self.session, &self.admission, sequence, epoch)
            .await
    }

    pub(super) async fn observed_snapshot(
        &self,
        shared: &Shared,
        sequence: u64,
        epoch: Option<&str>,
    ) -> Result<(Value, Option<tokio::sync::watch::Receiver<()>>), RpcError> {
        shared
            .http_run_snapshot_with(&self.session, &self.admission, sequence, epoch, |view| {
                let running = view.running
                    && view.current_admission.as_deref() == Some(self.admission.as_str());
                running.then(|| view.observe_run())
            })
            .await
    }

    pub(super) async fn cancel(&self, shared: &Arc<Shared>, access: &auth::Access) -> RpcResult {
        let session = shared.session(&self.session).await?;
        {
            let view = lock(&session.view);
            let receipt = view
                .authority
                .receipts
                .iter()
                .find(|r| r.id == self.admission)
                .ok_or_else(|| {
                    RpcError::new(4004, "not_found", "Run is unavailable in this session")
                })?;
            if receipt.actor.as_ref() != Some(&access.effect_actor()) {
                return Err(RpcError::new(
                    4403,
                    "permission_denied",
                    "Only the submitting operator may stop this run",
                ));
            }
        }
        // prompt.cancel rechecks the exact receipt while holding the turn lock.
        shared
            .dispatch(
                "prompt.cancel",
                &json!({"session_id":self.session,"admission_id":self.admission}),
                &http_peer(shared, access),
            )
            .await
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RunInput {
    input: String,
    pub(super) session_id: Option<String>,
    #[serde(default)]
    queued: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    if_busy: Option<String>,
}

fn unavailable() -> RpcError {
    RpcError::new(4004, "not_found", "This API run is unavailable")
}

fn session_prefix(access: &auth::Access) -> String {
    format!("api-session:{}:", access.run_scope())
}

pub(super) async fn session_for(
    shared: &Shared,
    access: &auth::Access,
    id: &str,
) -> Result<Arc<LiveSession>, RpcError> {
    let session = shared.session(id).await?;
    {
        let settings = lock(&session.settings);
        if settings.source != "api_server"
            || !settings
                .creation_key
                .as_deref()
                .is_some_and(|k| k.starts_with(&session_prefix(access)))
        {
            return Err(RpcError::new(
                4001,
                "foreign_session",
                "Choose a session created by this API credential, or open a new API session",
            ));
        }
    }
    Ok(session)
}

pub(super) fn metadata(session: &LiveSession) -> Value {
    let summary = lock(&session.summary);
    let view = lock(&session.view);
    json!({"id":summary.id,"session_id":summary.id,"title":summary.title,"source":"api_server",
        "created_at":summary.created_at,"updated_at":summary.updated_at,"running":view.running,
        "last_sequence":view.sequence,"replay_epoch":view.replay_epoch})
}

/// A normal session.create performs profile policy checks and persists a
/// keyed session. Always drop its transient subscription, even if the HTTP
/// client disconnected while the owner was publishing the session.
pub(super) async fn open_api_session(
    shared: &Arc<Shared>,
    access: &auth::Access,
    key: &str,
    title: Option<String>,
) -> Result<String, RpcError> {
    let peer = http_peer(shared, access);
    let params = json!({"source":"api_server","title":title,
        "request_id":format!("{}{key}",session_prefix(access))});
    let owner = shared.clone();
    tokio::spawn(async move {
        let snapshot = owner.dispatch("session.create", &params, &peer).await?;
        let id = required_string(&snapshot, "session_id")?.to_owned();
        if let Some(session) = owner.sessions.lock().await.get(&id) {
            peer.unsubscribe(session, &id);
        }
        Ok(id)
    })
    .await
    .map_err(RpcError::internal)?
}

impl Run {
    pub(super) fn id(&self, shared: &Shared) -> String {
        // A hosted profile uses its absolute filesystem path internally.
        // A public handle needs a stable scope, never the path itself.
        self.encode_id(&crate::transcript_page::profile_key(&shared.library))
    }

    fn encode_id(&self, scope: &str) -> String {
        let tuple = json!([scope, self.session, self.admission]);
        format!("run_{}", URL_SAFE_NO_PAD.encode(tuple.to_string()))
    }

    // Saved reservations and stream cursors can outlive an upgrade. Accept
    // exact legacy handles for this profile and turn only as input.
    pub(super) fn matches_id(&self, shared: &Shared, id: &str) -> bool {
        self.id(shared) == id || self.encode_id(&shared.profile_id) == id
    }

    fn parse(shared: &Shared, id: &str) -> Result<Self, RpcError> {
        let bytes = id
            .strip_prefix("run_")
            .filter(|s| s.len() <= 1024)
            .and_then(|s| URL_SAFE_NO_PAD.decode(s).ok())
            .ok_or_else(unavailable)?;
        let [_, session, admission]: [String; 3] =
            serde_json::from_slice(&bytes).map_err(|_| unavailable())?;
        let run = Self { session, admission };
        if !run.matches_id(shared, id) {
            return Err(unavailable());
        }
        Ok(run)
    }

    pub(super) async fn lookup(
        shared: &Shared,
        access: &auth::Access,
        id: &str,
    ) -> Result<Self, RpcError> {
        let run = Self::parse(shared, id)?;
        let session = session_for(shared, access, &run.session).await?;
        let view = lock(&session.view);
        let actor = access.effect_actor();
        if !view.authority.receipts.iter().any(|record| {
            record.id == run.admission
                && record.actor.as_ref() == Some(&actor)
                && record
                    .input_id
                    .as_deref()
                    .is_some_and(|input| input.starts_with("api-run:"))
        }) {
            return Err(unavailable());
        }
        Ok(run)
    }
}

pub(super) async fn admit(
    shared: &Arc<Shared>,
    access: &auth::Access,
    key: &str,
    input: RunInput,
) -> Result<(Run, bool), RpcError> {
    let id = match input.session_id {
        Some(id) => id,
        None => open_api_session(shared, access, key, None).await?,
    };
    let session = session_for(shared, access, &id).await?;
    let submission = format!("api-run:{key}");
    let replayed = shared.submission_receipt(&session, &submission).is_some();
    let receipt = shared
        .submit_http(
            &json!({"session_id":id,"submission_id":submission,
        "text":input.input,"queued":input.queued || input.if_busy.as_deref() == Some("queue")}),
            access.verified_identity().cloned(),
        )
        .await?;
    let admission = required_string(&receipt, "admission_id")?.to_owned();
    Ok((
        Run {
            session: id,
            admission,
        },
        replayed,
    ))
}

impl RunInput {
    pub(super) fn validate(&self) -> Result<(), RpcError> {
        match self.if_busy.as_deref() {
            None | Some("queue") => {}
            Some("steer" | "interrupt") => {
                return Err(RpcError::new(
                    -32602,
                    "unsupported_if_busy",
                    "Only if_busy=queue is supported; stop an exact run separately to interrupt it",
                ));
            }
            Some(_) => {
                return Err(RpcError::new(
                    -32602,
                    "invalid_if_busy",
                    "if_busy must be queue, steer or interrupt",
                ));
            }
        }
        if self.input.trim().is_empty() || self.input.len() > MAX_PROMPT_BYTES {
            return Err(RpcError::invalid(
                "Provide a non-empty input within the prompt limit",
            ));
        }
        Ok(())
    }
}

pub(super) fn key_storage_error(_: impl std::fmt::Display) -> RpcError {
    RpcError::new(
        4503,
        "storage_unavailable",
        "Cannot access the run request index. Retry with the same key.",
    )
}
pub(super) fn key_conflict() -> RpcError {
    RpcError::new(
        4001,
        "idempotency_key_conflict",
        "This Idempotency-Key is already bound to another request",
    )
}
pub(super) fn request_id() -> String {
    new_id()
}

pub(super) fn tool_update(shared: &Shared, kind: &str, event: &Value) -> Value {
    let provider = shared.provider();
    let mut protected: Vec<_> = provider.credential_values().collect();
    protected.push(&shared.token);
    tool_event(kind, event, &protected)
}

pub(super) fn tool_event(kind: &str, event: &Value, protected: &[&str]) -> Value {
    let payload = &event["payload"];
    let done = kind == "tool.completed";
    let content = if done {
        &payload["result"]
    } else {
        &payload["args"]
    };
    let raw = content
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| content.to_string());
    let preview = tool_preview(content, protected);
    let mut value = json!({"seq":event["seq"],"tool_id":payload["tool_id"],"tool":payload["name"],"preview":preview});
    if done {
        let parsed = serde_json::from_str::<Value>(&raw).ok();
        let result = parsed.as_ref().unwrap_or(content);
        value["error"] = json!(
            result["exit_code"].as_i64().is_some_and(|code| code != 0)
                || result
                    .get("error")
                    .is_some_and(|reason| !reason.is_null() && reason != false)
                || result["success"] == false
                || raw.trim_start().starts_with("BLOCKED:")
        );
    }
    value
}

fn tool_preview(content: &Value, protected: &[&str]) -> String {
    let raw = content.as_str().map(str::to_owned).unwrap_or_else(|| content.to_string());
    mercury_engine::memory_capture::redact_source_text(&raw, protected).chars().take(500).collect()
}

fn public_message(mut message: Value, protected: &[&str]) -> Value {
    if message["role"] == "tool" {
        for alias in ["text", "content"] {
            if let Some(content) = message.get_mut(alias) {
                *content = json!(tool_preview(content, protected));
            }
        }
    }
    if let Some(calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut) {
        for call in calls {
            if let Some(arguments) = call.get_mut("function").and_then(|function| function.get_mut("arguments")) {
                *arguments = json!(tool_preview(arguments, protected));
            }
        }
    }
    message
}

impl View {
    pub(super) fn observe_run(&mut self) -> tokio::sync::watch::Receiver<()> {
        self.run_updates
            .get_or_insert_with(|| tokio::sync::watch::Sender::new(()))
            .subscribe()
    }

    pub(super) fn replay_requires_snapshot(&self, cursor: u64, epoch: Option<&str>) -> bool {
        epoch.is_some_and(|epoch| epoch != self.replay_epoch)
            || (cursor != 0 && epoch.is_none())
            || cursor > self.sequence
            || cursor < self.evicted_through
    }

    pub(super) fn replay_after(&self, cursor: u64) -> impl Iterator<Item = &Value> {
        self.replay
            .iter()
            .filter(move |event| event["seq"].as_u64().is_some_and(|seq| seq > cursor))
    }
}

/// Profile-owned inbound requests share the native cursor and receipt.
pub(crate) mod inbound {
    //! One observer per request. Dropping it leaves execution with the owner.
    use crate::run_projection::Run;
    use crate::*;
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use mercury_engine::Turn;
    use tokio::sync::{Mutex, MutexGuard, watch};

    pub(crate) type RequestLocks = Arc<[Mutex<()>; 32]>;

    pub(crate) fn user_request(receipt: &Receipt) -> bool {
        matches!(receipt.actor, Some(EffectActor::Operator { .. })) && receipt.is_inbound_submission()
    }

    #[derive(Clone)]
    pub struct Caller {
        pub(crate) access: Arc<auth::Access>,
        locks: RequestLocks,
    }

    impl Caller {
        pub(crate) fn new(access: auth::Access, locks: RequestLocks) -> Self {
            Self {
                access: Arc::new(access),
                locks,
            }
        }

        pub(crate) async fn lock(&self, key: Option<&str>) -> Option<MutexGuard<'_, ()>> {
            let stripe = blake3::hash(key?.as_bytes()).as_bytes()[0] as usize;
            Some(self.locks[stripe % self.locks.len()].lock().await)
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub enum Mode {
        Chat,
        Response,
        Background,
    }

    impl Mode {
        pub(crate) fn submission_id(self, suffix: &str) -> String {
            let prefix = match self {
                Self::Chat => "inbound",
                Self::Response => "inbound-response",
                Self::Background => "inbound-background",
            };
            format!("{prefix}:{suffix}")
        }

        pub(crate) fn check_retry(
            self,
            session: &LiveSession,
            suffix: &str,
        ) -> Result<(), Failure> {
            let other: Vec<_> = [Self::Chat, Self::Response, Self::Background]
                .into_iter()
                .filter(|mode| *mode != self)
                .map(|mode| mode.submission_id(suffix))
                .collect();
            if lock(&session.view)
                .authority
                .receipts
                .iter()
                .filter_map(|r| r.input_id.as_ref())
                .any(|id| other.contains(id))
            {
                return Err(Failure::server(
                    StatusCode::CONFLICT,
                    "Idempotency-Key was reused with a different operation",
                    "admission_conflict",
                ));
            }
            Ok(())
        }
    }

    pub struct Ticket {
        shared: Arc<Shared>,
        caller: Caller,
        session: Arc<LiveSession>,
        run: Run,
        mode: Mode,
        sequence: u64,
        epoch: Option<String>,
        changes: Option<watch::Receiver<()>>,
        deadline: Instant,
    }

    pub(crate) fn unavailable() -> Failure {
        Failure::server(
            StatusCode::NOT_FOUND,
            "Response not found",
            "response_not_found",
        )
    }

    // An ID locates a receipt, never authorizes it. Keep profile paths, upstream
    // keys and prompts out of the identifier, including its decoded bytes.
    fn locator(profile: &str, run: &Run) -> String {
        let scope = blake3::hash(profile.as_bytes()).to_hex();
        URL_SAFE_NO_PAD.encode(json!([scope.as_str(), run.session, run.admission]).to_string())
    }

    pub(crate) fn parse(profile: &str, id: &str) -> Result<Run, Failure> {
        let bytes = id
            .strip_prefix("resp_")
            .filter(|s| s.len() <= 1024)
            .and_then(|s| URL_SAFE_NO_PAD.decode(s).ok())
            .ok_or_else(unavailable)?;
        let [_, session, admission]: [String; 3] =
            serde_json::from_slice(&bytes).map_err(|_| unavailable())?;
        let run = Run { session, admission };
        if format!("resp_{}", locator(profile, &run)) != id {
            return Err(unavailable());
        }
        Ok(run)
    }

    impl Ticket {
        pub(crate) fn new(
            shared: Arc<Shared>,
            caller: Caller,
            session: Arc<LiveSession>,
            id: String,
            admission: String,
            mode: Mode,
        ) -> Self {
            Self {
                shared,
                caller,
                session,
                run: Run {
                    session: id,
                    admission,
                },
                mode,
                sequence: 0,
                epoch: None,
                changes: None,
                deadline: Instant::now() + TURN_TIMEOUT,
            }
        }

        pub fn id(&self) -> String {
            locator(&self.shared.profile_id, &self.run)
        }

        pub fn admission_id(&self) -> &str {
            &self.run.admission
        }

        pub fn session_id(&self) -> &str {
            &self.run.session
        }

        pub async fn cancel(&self) -> Result<(), Failure> {
            if self.mode != Mode::Background {
                return Err(Failure::invalid(
                    "Only background responses can be cancelled",
                    None,
                ));
            }
            self.check_access()?;
            self.run
                .cancel(&self.shared, &self.caller.access)
                .await
                .map_err(|error| rpc_error(&error))?;
            Ok(())
        }

        fn check_access(&self) -> Result<(), Failure> {
            if self.caller.access.inactive() {
                return Err(Failure::server(
                    StatusCode::UNAUTHORIZED,
                    "Run access ended",
                    "invalid_api_key",
                ));
            }
            if self.shared.shutdown.is_cancelled() {
                return Err(Failure::server(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Gateway is shutting down",
                    "gateway_shutting_down",
                ));
            }
            if Instant::now() >= self.deadline {
                return Err(Failure::server(
                    StatusCode::GATEWAY_TIMEOUT,
                    "The agent turn exceeded the inbound time limit",
                    "gateway_timeout",
                ));
            }
            Ok(())
        }

        pub async fn next_snapshot(&mut self) -> Result<Value, Failure> {
            if let Some(mut changes) = self.changes.take() {
                // Also recheck a quiet queue after recovery or credential expiry.
                tokio::select! {
                    _ = changes.changed() => {},
                    _ = self.shared.shutdown.cancelled() => {},
                    _ = tokio::time::sleep(Duration::from_secs(5)) => {},
                }
            }
            self.check_access()?;
            let (mut snapshot, index) = self.read()?;
            if snapshot["settled"] == true {
                snapshot["usage"] = json!(turn_usage(self.session.dir.clone(), index).await);
            }
            Ok(snapshot)
        }

        pub async fn wait(&mut self) -> Result<Value, Failure> {
            loop {
                let state = self.next_snapshot().await?;
                if state["settled"] == true {
                    return Ok(state);
                }
            }
        }

        fn read(&mut self) -> Result<(Value, Option<usize>), Failure> {
            let mut view = lock(&self.session.view);
            // Subscribe before releasing the lock so no wakeup can land between
            // observing an in-flight turn and waiting for its next event.
            self.changes = Some(view.observe_run());
            let receipt = view
                .authority
                .receipts
                .iter()
                .find(|r| r.id == self.run.admission)
                .ok_or_else(unavailable)?;
            let status = status(receipt);
            let settled = !matches!(status, "queued" | "in_progress");
            let active = view.running && view.current_admission.as_deref() == Some(&receipt.id);
            // A queued request has no deltas yet. On activation, only events
            // after its own claim can be missing. Never skip an eviction
            // inside that range, even for a newly reconnected observer.
            // A first lookup of a settled receipt is entirely backed by
            // stored messages. There is no live prefix to recover.
            let cursor = if status == "queued" || (settled && self.epoch.is_none()) {
                view.sequence
            } else if active {
                self.sequence.max(view.admission_cursor)
            } else {
                self.sequence
            };
            let epoch = self.epoch.get_or_insert_with(|| view.replay_epoch.clone());
            let gap = view.replay_requires_snapshot(cursor, Some(epoch));
            let (delta, ends) = if !gap && (active || (self.sequence != 0 && settled)) {
                adapter_output(
                    view.replay_after(cursor),
                    &receipt.id,
                    active && !settled,
                )
            } else {
                (String::new(), Vec::new())
            };
            self.sequence = view.sequence;
            let turn = receipt.turn_index.and_then(|i| view.history.turns.get(i));
            let mut state = json!({
                "model": receipt.model, "created": receipt.admitted_ns / 1_000_000_000,
                "background": self.mode == Mode::Background, "status": status, "settled": settled,
                "delta":delta, "segment_ends":ends, "gap":gap,
            });
            if settled {
                state["text"] = json!(final_text(receipt, turn));
                // Legacy Chat retries held updates until a tool boundary and could
                // suppress them entirely. Their saved indices do not identify live text.
                if self.mode != Mode::Chat || !automation(Some(receipt)) {
                    state["narration"] = json!(narration(turn));
                }
                state["tools"] = json!(completed_tools(turn));
            }
            Ok((state, receipt.turn_index))
        }
    }

    fn status(receipt: &Receipt) -> &'static str {
        match receipt.status.as_str() {
            "queued" => "queued",
            "unknown" | "parked" => "failed",
            "terminal" => match receipt.outcome.as_deref() {
                Some("complete") => "completed",
                Some("cancelled" | "interrupted") => "cancelled",
                _ => "failed",
            },
            _ => "in_progress",
        }
    }

    fn final_text<'a>(receipt: &'a Receipt, turn: Option<&'a Turn>) -> &'a str {
        receipt
            .result
            .as_ref()
            .and_then(|value| value["text"].as_str())
            .or_else(|| {
                turn?.entries.iter().rev().find_map(|entry| match entry {
                    Entry::Assistant { text, .. } => Some(text.as_str()),
                    _ => None,
                })
            })
            .unwrap_or_default()
    }

    // Only assistant text preceding the final segment belongs to the
    // narration. Never expose user corrections, hidden reasoning or tool data.
    fn narration(turn: Option<&Turn>) -> Vec<&str> {
        let mut messages: Vec<_> = turn.into_iter()
            .flat_map(|turn| &turn.entries)
            .filter_map(|entry| match entry {
                Entry::Assistant { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        messages.pop();
        messages.retain(|text| !text.is_empty());
        messages
    }

    fn completed_tools(turn: Option<&Turn>) -> Vec<Value> {
        turn.into_iter()
            .flat_map(|turn| &turn.entries)
            .filter_map(|entry| match entry {
                Entry::Tool { name, approved, .. } => {
                    Some(json!({"name":name,"approved":approved}))
                }
                _ => None,
            })
            .collect()
    }

    // The receipt holds the final assistant segment, excluding pre-tool narration.
    // Preserve every boundary as a UTF-8 byte offset within this batch. A slow
    // observer can see several segments at once. Never forward the user's correction.
    // At settlement only the receipt may supply new text.
    fn adapter_output<'a>(
        events: impl Iterator<Item = &'a Value>,
        admission: &str,
        active: bool,
    ) -> (String, Vec<usize>) {
        let mut delta = String::new();
        let mut segment_ends = Vec::new();
        for event in events.filter(|event| event["admission_id"] == admission) {
            match event["type"].as_str() {
                Some("message.interim" | "message.correction") => segment_ends.push(delta.len()),
                Some("message.delta") if active => {
                    if let Some(text) = event["payload"]["text"].as_str() {
                        delta.push_str(text);
                    }
                }
                _ => {}
            }
        }
        (delta, segment_ends)
    }

    #[derive(Debug)]
    pub struct Failure {
        pub status: StatusCode,
        pub message: String,
        pub code: String,
    }
    impl Failure {
        pub(crate) fn server(status: StatusCode, message: impl Into<String>, code: &str) -> Self {
            Self {
                status,
                message: message.into(),
                code: code.into(),
            }
        }
        pub(crate) fn invalid(message: impl Into<String>, _: Option<&str>) -> Self {
            Self::server(StatusCode::BAD_REQUEST, message, "invalid_params")
        }
    }

    const TURN_TIMEOUT: Duration = Duration::from_secs(600);

    async fn turn_usage(dir: PathBuf, turn_index: Option<usize>) -> Option<Value> {
        let records = tokio::task::spawn_blocking(move || mercury_engine::usage::read(&dir))
            .await
            .ok()?
            .ok()?;
        let turn = turn_index?;
        let mut prompt_tokens = 0u64;
        let mut completion_tokens = 0u64;
        let mut reported = false;
        for record in records.iter().filter(|record| record.turn == turn) {
            reported = true;
            prompt_tokens = prompt_tokens.saturating_add(record.usage.prompt());
            completion_tokens = completion_tokens.saturating_add(record.usage.output);
        }
        reported.then(|| {
            json!({
                "prompt_tokens": prompt_tokens,
                "completion_tokens": completion_tokens,
                "total_tokens": prompt_tokens.saturating_add(completion_tokens),
            })
        })
    }

    pub(crate) fn rpc_error(error: &RpcError) -> Failure {
        let reason = error.data["reason"].as_str().unwrap_or("");
        match reason {
            "owner_draining" | "shutdown" => Failure::server(
                StatusCode::SERVICE_UNAVAILABLE,
                "Gateway request failed",
                reason,
            ),
            // Static message: session-open errors can embed library/IO detail.
            "not_found" => Failure::server(
                StatusCode::NOT_FOUND,
                "Session not found",
                "session_not_found",
            ),
            "invalid_params" => Failure::invalid("Gateway request failed", None),
            "admission_conflict" => Failure::server(
                StatusCode::CONFLICT,
                "Submission identity was reused with a different payload",
                "admission_conflict",
            ),
            _ => Failure::server(
                StatusCode::INTERNAL_SERVER_ERROR,
                "The gateway could not run this request",
                "internal_error",
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Clarification, Config, Gateway, GatewayConfig, History};
    use mercury_engine::{Entry, Status, ToolCall, Turn};

    #[tokio::test]
    async fn gap_and_epoch_recovery_bound_tool_aliases_without_changing_history_or_pending_requests() {
        let home = tempfile::tempdir().unwrap();
        let credential = "fixture-provider-private-value";
        let gateway = Gateway::start(GatewayConfig::new(home.path(), Config {
            base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: credential.into(), ..Default::default()
        })).await.unwrap();
        let shared = &gateway.shared;
        let chat = shared.library.create_session(None, Some("Replay")).unwrap();
        let session = shared.session(&chat.id).await.unwrap();
        let raw = format!("{credential} {} {}", shared.token, "界🙂".repeat(800));
        for (kind, field) in [("tool.started", "args"), ("tool.completed", "result")] {
            let mut event = json!({"seq":1,"payload":{"tool_id":"call-1","name":"fixture"}});
            event["payload"][field] = json!(raw);
            let projected = tool_update(shared, kind, &event);
            assert!(!projected.to_string().contains(credential));
            assert!(!projected.to_string().contains(&shared.token));
            assert!(projected["preview"].as_str().unwrap().chars().count() <= 500);
        }
        let entries = vec![
            Entry::Assistant { text: "ordinary assistant text".into(), continuation: None,
                calls: vec![ToolCall { id: "call-1".into(), name: "fixture".into(), arguments: raw.clone() }] },
            Entry::Tool { id: "call-1".into(), name: "fixture".into(), approved: true, result: raw.clone(), content: None },
        ];
        let receipt: Receipt = serde_json::from_value(json!({"id":"run-1","text":"question","attachments":[],
            "model":"fixture","options":{},"sequence":1,"generation":1,"status":"started","turn_index":0,"admitted_ns":1})).unwrap();
        let identity = receipt.effect_identity(&shared.profile_id, &chat.id);
        let pending = json!({"prompt_id":"pending-1","question":"Continue?","execution_generation":1});
        let (answer, _waiting) = async_channel::bounded(1);
        {
            let mut view = lock(&session.view);
            view.history = History::default();
            view.history.turns.push(Turn { prompt: "question".into(), context: String::new(), attachments: vec![],
                model: "fixture".into(), entries: entries.clone(), status: Status::Running, message_times: vec![] });
            view.authority.receipts.push_back(receipt);
            view.running = true;
            view.current_admission = Some("run-1".into());
            view.sequence = 30;
            view.evicted_through = 20;
            view.replay_epoch = "current-epoch".into();
            view.clarifications.insert("pending-1".into(), Clarification { identity, payload: pending.clone(), expires_ms: i64::MAX, answer });
        }
        for (cursor, epoch) in [(0, "current-epoch"), (30, "previous-epoch")] {
            let snapshot = shared.http_run_snapshot(&chat.id, "run-1", cursor, Some(epoch)).await.unwrap();
            assert_eq!(snapshot["snapshot_required"], true);
            assert_eq!(snapshot["open_requests"], json!([pending]));
            let messages = snapshot["messages"].as_array().unwrap();
            let assistant = messages.iter().find(|message| message["role"] == "assistant").unwrap();
            assert_eq!(assistant["text"], "ordinary assistant text");
            assert_eq!(assistant["content"], "ordinary assistant text");
            assert_eq!(assistant["tool_calls"][0]["id"], "call-1");
            assert!(assistant["tool_calls"][0]["function"]["arguments"].as_str().unwrap().chars().count() <= 500);
            let tool = messages.iter().find(|message| message["role"] == "tool").unwrap();
            assert_eq!(tool["tool_call_id"], "call-1");
            assert_eq!(tool["text"], tool["content"]);
            assert!(tool["text"].as_str().unwrap().chars().count() <= 500);
            let serialized = snapshot.to_string();
            assert!(!serialized.contains(credential));
            assert!(!serialized.contains(&shared.token));
        }
        {
            let mut view = lock(&session.view);
            assert_eq!(view.history.turns[0].entries, entries);
            view.running = false;
            view.current_admission = None;
            view.authority.receipts.clear();
            view.clarifications.clear();
        }
        drop(session);
        gateway.shutdown().await.unwrap();
    }
}
