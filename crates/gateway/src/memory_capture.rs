//! Reconcile copied-source receipts from the committed native record.
use super::*;
use mercury_engine::memory_capture::CapturedReasoningSummary;
use mercury_library::{
    SessionSource,
    memory_plugin::{MemorySources, MemoryStore},
};

#[derive(Deserialize)]
pub(super) struct CommittedRecord {
    #[serde(flatten)]
    pub(super) history: History,
    pub(super) authority: Option<Authority>,
}

/// Written in the same native record as the shortened transcript.
#[derive(Clone, Deserialize, Serialize)]
pub(super) struct CommittedRewind {
    request_id: String,
    event_id: String,
    kept_turns: usize,
    // Older rewinds used contiguous row IDs. Keep those IDs until the next rewind.
    #[serde(default)]
    removed_rows: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    through_turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    removed_turns: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    authority_epoch: Option<u64>,
    generation: u64,
    revision: u64,
    preceding_head: Option<[u8; 32]>,
    last_surviving_message_uid: Option<String>,
    #[serde(default)]
    surviving_capture_generation: u64,
    removed_message_uids: Vec<String>,
    #[serde(default)]
    acknowledged: bool,
    #[serde(default)]
    resulting_head: Option<[u8; 32]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    protected: Option<ProtectedSourceActor>,
}

#[derive(Clone, Deserialize, Serialize)]
struct ProtectedSourceActor {
    route: governed_memory::ProtectedRoute,
    login: auth::mercury::VerifiedLogin,
}

#[derive(Deserialize, Serialize)]
pub(super) struct ProtectedDeletion {
    actor: ProtectedSourceActor,
    preceding_head: Option<[u8; 32]>,
}

impl CommittedRewind {
    pub(super) fn process_epoch(&self) -> Option<u64> {
        self.authority_epoch.map(|_| self.generation)
    }
}

enum RewindTarget<'a> {
    Keep(usize),
    Through(&'a str),
}

impl<'a> RewindTarget<'a> {
    fn read(params: &'a Value) -> Result<Self, RpcError> {
        match (params.get("keep_turns"), params.get("through_turn_id")) {
            (Some(count), None) => count.as_u64()
                .and_then(|count| usize::try_from(count).ok())
                .map(Self::Keep)
                .ok_or_else(|| RpcError::invalid("keep_turns must be a non-negative integer")),
            (None, Some(id)) => id.as_str().filter(|id| !id.is_empty() && id.len() <= 256)
                .map(Self::Through)
                .ok_or_else(|| RpcError::invalid("through_turn_id must contain 1-256 bytes")),
            _ => Err(RpcError::invalid("Specify exactly one of keep_turns or through_turn_id")),
        }
    }

    fn matches(&self, receipt: &CommittedRewind) -> bool {
        match self {
            Self::Keep(count) => receipt.through_turn_id.is_none() && *count == receipt.kept_turns,
            Self::Through(id) => receipt.through_turn_id.as_deref() == Some(*id),
        }
    }

    fn resolve(&self, session_id: &str, view: &View) -> Result<usize, RpcError> {
        let total = view.history.turns.len();
        let kept = match self {
            Self::Keep(count) => *count,
            Self::Through(id) => {
                let receipts: HashMap<_, _> = view.authority.receipts.iter()
                    .filter_map(|receipt| receipt.turn_index.map(|index| (index, receipt)))
                    .collect();
                (0..total)
                    .find(|index| transcript_turn_id(session_id, *index, receipts.get(index).copied()) == *id)
                    .map(|index| index + 1)
                    .ok_or_else(|| RpcError::fenced(
                        "turn_not_found", "Turn is unavailable; resume before rewinding", view,
                    ))?
            }
        };
        if kept >= total {
            return Err(RpcError::invalid("Rewind must remove at least one committed turn"));
        }
        Ok(kept)
    }
}

impl CommittedRewind {
    fn response(&self, session_id: &str) -> Value {
        let mut response = json!({
            "session_id":session_id, "operation":"rewind", "revision":self.revision,
            "execution_generation":self.generation, "kept_turns":self.kept_turns,
            "memory_synced":self.acknowledged, "ok":true,
        });
        if let Some(epoch) = self.authority_epoch {
            response["authority_epoch"] = json!(epoch);
        }
        if let Some(removed) = self.removed_turns {
            response["removed_turns"] = json!(removed);
        }
        response
    }
}

pub(super) fn retention_handler(
    session: &Arc<LiveSession>,
    memory: Arc<dyn MemoryStore>,
    binding: CaptureBinding,
    session_id: &str,
    admission: &Receipt,
) -> Arc<dyn Fn() -> Result<String> + Send + Sync> {
    let session = Arc::downgrade(session);
    let id = admission.id.clone();
    let generation = admission.generation;
    let key = mercury_engine::memory_capture::retention_turn_key(session_id, &id, generation);
    Arc::new(move || {
        let session = session.upgrade().context("Memory source is unavailable")?;
        let summary = lock(&session.summary);
        ensure!(!summary.archived && !source_ended(&session.dir), "Memory source is unavailable");
        drop(summary);
        ensure!(lock(&session.settings).memory_binding.as_ref() == Some(&binding),
            "Memory source binding changed");
        let mut view = lock(&session.view);
        ensure!(view.running && view.current_admission.as_deref() == Some(id.as_str())
                && view.generation == generation, "Memory turn is unavailable");
        let mut authority = view.authority.clone();
        let receipt = authority.receipts.iter_mut().find(|row| row.id == id && row.generation == generation)
            .filter(|row| row.ordinary_chat).context("Memory turn was not admitted")?;
        let retention = match receipt.memory_retention {
            Some(retention) => retention,
            None => {
                let retention = memory.prepare_memory_retention(&binding, key)?
                    .context("Memory creation is unavailable")?;
                receipt.memory_retention = Some(retention);
                authority.persist(&session.writer, None)?;
                view.authority = authority;
                retention
            }
        };
        Ok(retention.request_id.iter().map(|byte| format!("{byte:02x}")).collect())
    })
}

impl Shared {
    pub(super) async fn rewind_preview(
        &self,
        session: &LiveSession,
        params: &Value,
        peer: &Peer,
    ) -> RpcResult {
        require_recovery_owner(peer)?;
        let target = RewindTarget::read(params)?;
        let _order = self.catalog_edits.lock().await;
        let id = Self::rewind_source(session)?;
        let view = lock(&session.view);
        self.check_rewind_idle(session, &view)?;
        let _engine = session.engine.try_lock().map_err(|_| {
            RpcError::fenced("session_busy", "Owner is still using the engine", &view)
        })?;
        let kept = target.resolve(&id, &view)?;
        Ok(json!({
            "session_id":id, "kept_turns":kept, "removed_turns":view.history.turns.len() - kept,
            "revision":view.revision, "execution_generation":view.generation, "authority_epoch":self.authority_epoch,
        }))
    }

    fn rewind_source(session: &LiveSession) -> Result<String, RpcError> {
        let summary = lock(&session.summary);
        let settings = lock(&session.settings);
        if !operator_conversation(&summary, &settings) {
            return Err(RpcError::unsupported("Rewind requires an unarchived native conversation owned by this profile"));
        }
        Ok(summary.id.clone())
    }

    fn check_rewind_idle(&self, session: &LiveSession, view: &View) -> Result<(), RpcError> {
        if self.shutdown.is_cancelled() {
            return Err(RpcError::fenced("shutdown", "Gateway is shutting down", view));
        }
        if view.running
            || view.authority.receipts.iter().any(|row| row.status != "terminal")
            || view.history.turns.iter().any(|turn| turn.status == Status::Running)
            || !view.approvals.is_empty()
            || !view.clarifications.is_empty()
            || session.processes.has_running_jobs()
        {
            return Err(RpcError::fenced(
                "session_busy", "Finish or cancel outstanding work before rewinding", view,
            ));
        }
        if view.authority.receipts.iter().any(|row| {
            row.capture.as_ref().is_some_and(|marker| marker.staging && marker.receipt.is_none())
        }) {
            self.memory.wake.notify_one();
            return Err(RpcError::fenced(
                "memory_capture_pending",
                "Memory is staging a copied turn. Retry the rewind after it is recorded.",
                view,
            ));
        }
        Ok(())
    }

    pub(super) async fn rewind_committed(
        &self,
        session: &LiveSession,
        params: &Value,
        peer: &Peer,
    ) -> RpcResult {
        let locality = peer.local_native || peer.member.is_some() || peer.verified_identity.as_ref()
            .is_some_and(|login| self.auth.is_oauth_owner(login.identity()));
        if !locality { return Err(teams::denied()); }
        let request = required_string(params, "request_id")?;
        if request.is_empty() || request.len() > 256 {
            return Err(RpcError::invalid("request_id must contain 1-256 bytes"));
        }
        let target = RewindTarget::read(&params["payload"])?;
        let from_preview = matches!(target, RewindTarget::Through(_));
        if from_preview {
            require_recovery_owner(peer)?;
        }
        let _order = self.catalog_edits.lock().await;
        let summary = lock(&session.summary).clone();
        if !matches!(summary.source, SessionSource::Native) {
            return Err(RpcError::unsupported("Rewind requires a native conversation"));
        }
        let id = summary.id.clone();
        let mut settings = lock(&session.settings);
        if from_preview && !operator_conversation(&summary, &settings) {
            return Err(RpcError::unsupported("Rewind requires an unarchived native conversation owned by this profile"));
        }
        let protected = self.protected_source_actor(&summary, &settings, peer, false)?;
        if !peer.local_native && peer.member.is_none() && protected.is_none() {
            return Err(teams::denied());
        }
        if let Some(actor) = &protected && settings.governed_memory.as_ref() != Some(&actor.route) {
            let mut planned = settings.clone();
            planned.governed_memory = Some(actor.route.clone());
            planned.save(&session.dir).map_err(RpcError::internal)?;
            *settings = planned;
        }
        let bound_source = settings.memory_binding.is_some() || settings.governed_memory.is_some();
        drop(settings);
        let response = {
            let mut view = lock(&session.view);
            if let Some(old) = view
                .authority
                .source_rewinds
                .iter()
                .find(|old| old.request_id == request)
            {
                if !target.matches(old) {
                    return Err(RpcError::new(
                        4001,
                        "request_conflict",
                        "Rewind request identity was reused",
                    ));
                }
                return Ok(old.response(&id));
            }
            let expected_epoch = params.get("expected_authority_epoch");
            if expected_epoch.is_some() || matches!(target, RewindTarget::Through(_)) {
                let epoch = expected_epoch.and_then(Value::as_u64).ok_or_else(|| {
                    RpcError::invalid("expected_authority_epoch must be a non-negative integer")
                })?;
                if epoch != self.authority_epoch {
                    let mut error = RpcError::fenced("owner_changed", "The gateway restarted; preview before rewinding", &view);
                    error.data["authority_epoch"] = json!(self.authority_epoch);
                    return Err(error);
                }
            }
            view.authority.route.require_unhosted_maintenance()?;
            if params["expected_revision"].as_u64() != Some(view.revision)
                || params["expected_generation"].as_u64() != Some(view.generation)
            {
                let mut error = RpcError::fenced(
                    "revision_conflict",
                    "Session changed; resume before rewinding",
                    &view,
                );
                error.data["authority_epoch"] = json!(self.authority_epoch);
                return Err(error);
            }
            self.check_rewind_idle(session, &view)?;
            // The open conversation has its own copy of the transcript.
            let mut engine = session.engine.try_lock().map_err(|_| {
                RpcError::fenced("session_busy", "Owner is still using the engine", &view)
            })?;
            let kept = target.resolve(&id, &view)?;
            let generation = view
                .generation
                .checked_add(1)
                .ok_or_else(|| RpcError::internal("generation overflow"))?;
            let revision = view
                .revision
                .checked_add(1)
                .ok_or_else(|| RpcError::internal("revision overflow"))?;
            let mut authority = view.authority.clone();
            let previous_generation = authority.source_rewinds.last().map_or(0, |row| row.generation)
                .max(authority.move_generation());
            let mut change = CommittedRewind {
                request_id: request.to_owned(),
                event_id: format!("rewind-{}", new_id()),
                kept_turns: kept,
                removed_rows: view.history.turns[kept..].iter().map(|turn| 1 + turn.entries.len()).sum(),
                through_turn_id: match target {
                    RewindTarget::Keep(_) => None,
                    RewindTarget::Through(id) => Some(id.to_owned()),
                },
                removed_turns: Some(view.history.turns.len() - kept),
                authority_epoch: Some(self.authority_epoch),
                generation,
                revision,
                preceding_head: authority.move_head_after_rewinds(),
                last_surviving_message_uid: None,
                surviving_capture_generation: 0,
                removed_message_uids: Vec::new(),
                acknowledged: !bound_source,
                resulting_head: None,
                protected,
            };
            for admission in &mut authority.receipts {
                let Some(index) = admission.turn_index else {
                    continue;
                };
                if let Some(marker) = &admission.capture {
                    let original = view.history.turns.get(index).ok_or_else(|| {
                        RpcError::internal("capture points outside committed transcript")
                    })?;
                    let rows = marker.verified_rows(original).map_err(RpcError::internal)?;
                    if let Some(receipt) = &marker.receipt {
                        if admission.generation > previous_generation {
                            change.preceding_head = Some(receipt.source_sha256);
                        }
                        if index < kept {
                            change.last_surviving_message_uid =
                                rows.last().map(|row| row.message_uid.clone());
                            change.surviving_capture_generation = admission.generation;
                        } else {
                            change
                                .removed_message_uids
                                .extend(rows.into_iter().map(|row| row.message_uid));
                        }
                    }
                }
                if index >= kept {
                    // Retain submission identity so an old delivery cannot regenerate a removed turn.
                    admission.turn_index = None;
                    admission.capture = None;
                    // There is no turn left to deliver.
                    if admission.python_delivery == Some(python_memory::PythonDelivery::Pending) {
                        admission.python_delivery = Some(python_memory::PythonDelivery::Ineligible);
                    }
                    admission.redact_rewound_payload().map_err(RpcError::internal)?;
                    admission.outcome = Some("rewound".into());
                    admission.result = Some(json!({"status":"rewound"}));
                }
            }
            authority.restored_times.retain(|index, _| *index < kept);
            authority.generation = generation;
            let response = change.response(&id);
            let protected = change.protected.clone();
            authority.source_rewinds.push(change);
            let mut history = view.history.clone();
            history.rewind(kept);
            self.source_publication(peer.member, &summary, "rewind_session", protected.as_ref(), || {
                authority.persist(&session.writer, Some(&history)).map_err(RpcError::internal)
            })?;
            engine.accept_committed_history(history.clone());
            engine.set_process_rewind_epoch(generation);
            view.history = history;
            view.authority = authority;
            view.generation = generation;
            view.revision = revision;
            view.replay.clear();
            view.replay_bytes = 0;
            self.emit_locked(session, &id, &mut view, "session.updated", response.clone());
            view.evicted_through = view.sequence;
            response
        };
        self.memory.wake.notify_one();
        self.emit(session, "session.info", self.info(session));
        Ok(response)
    }

    fn protected_source_actor(
        &self, summary: &SessionSummary, settings: &Settings, peer: &Peer, delete: bool,
    ) -> Result<Option<ProtectedSourceActor>, RpcError> {
        let route = if let Some(saved) = &settings.governed_memory {
            Some(saved.clone())
        } else if self.requires_governed_memory().map_err(RpcError::internal)? && settings.memory_binding.is_some() {
            Some(self.protected_route(summary, settings.memory_binding.as_ref()).map_err(|_| teams::denied())?
                .ok_or_else(teams::denied)?)
        } else {
            None
        };
        let Some(route) = route else {
            if !peer.local_native && settings.memory_binding.is_some() {
                return Err(teams::denied());
            }
            return Ok(None);
        };
        let login = peer.verified_identity.clone().ok_or_else(teams::denied)?;
        #[cfg(feature = "reliquary")]
        {
            use reliquary_governance::Permission;
            let permission = if delete { Permission::WithdrawSource } else { Permission::RewindSource };
            self.check_protected(&route, &login, permission).map_err(|_| teams::denied())?;
            Ok(Some(ProtectedSourceActor { route, login }))
        }
        #[cfg(not(feature = "reliquary"))]
        { let _ = (route, login, delete); Err(teams::denied()) }
    }

    fn source_publication<T>(
        &self,
        member: Option<teams::PolicyActor>,
        summary: &SessionSummary,
        action: &str,
        protected: Option<&ProtectedSourceActor>,
        commit: impl FnOnce() -> Result<T, RpcError>,
    ) -> Result<T, RpcError> {
        let Some(protected) = protected else {
            return self.member_session_publication(member, summary, &[action], commit);
        };
        #[cfg(feature = "reliquary")]
        {
            use reliquary_governance::{AccessRequest, Permission};
            let route = &protected.route;
            let (catalog, actor) = self.governed_actor(route, &protected.login)
                .map_err(|_| teams::denied())?;
            let scope = route.scope;
            if member.is_some() && self.member_session_scope(actor.profile(), summary)? != scope {
                return Err(teams::denied());
            }
            let change = if action == "delete_session" {
                Permission::WithdrawSource
            } else {
                Permission::RewindSource
            };
            let requests = [
                AccessRequest::Scope { scope, permission: teams::permission(action)? },
                AccessRequest::Rel { scope, owner: route.owner, permission: change },
            ];
            catalog.with_authorized_publication(&actor, &requests, |_| commit())
                .map_err(|_| teams::denied())?
        }
        #[cfg(not(feature = "reliquary"))]
        { let _ = protected; Err(teams::denied()) }
    }

    pub(super) fn publish_deletion<T>(
        &self,
        member: Option<teams::PolicyActor>,
        summary: &SessionSummary,
        protected: Option<&ProtectedDeletion>,
        commit: impl FnOnce() -> Result<T, RpcError>,
    ) -> Result<T, RpcError> {
        self.source_publication(member, summary, "delete_session", protected.map(|source| &source.actor), commit)
    }

    pub(super) fn plan_protected_deletion(
        &self, summary: &SessionSummary, peer: &Peer,
    ) -> Result<Option<ProtectedDeletion>, RpcError> {
        let settings = Settings::read(&summary.directory).map_err(RpcError::internal)?;
        let Some(actor) = self.protected_source_actor(summary, &settings, peer, true)? else {
            return Ok(None);
        };
        let authority = read_record(&summary.directory).map_err(RpcError::internal)?.authority;
        let preceding_head = if let Some(authority) = authority {
            if authority.source_rewinds.iter().any(|change| !change.acknowledged)
                || authority.receipts.iter().any(|receipt| receipt.capture.as_ref().is_some_and(|mark| mark.staging && mark.receipt.is_none()))
            {
                return Err(RpcError::new(4001, "memory_capture_pending", "Wait for the committed memory source update before deletion"));
            }
            authority.current_source_head()
        } else { None };
        Ok(Some(ProtectedDeletion { actor, preceding_head }))
    }

    pub(super) fn pending_memory_capture(
        &self,
        session: &LiveSession,
        admission: &Receipt,
        index: usize,
        history: &History,
        reasoning_summaries: Vec<CapturedReasoningSummary>,
    ) -> Option<PendingMemoryCapture> {
        if !admission.ordinary_chat
            || admission.turn_index != Some(index)
            || source_ended(&session.dir)
        {
            return None;
        }
        let turn = history.turns.get(index)?;
        if !turn.attachments.is_empty() || !turn.context.is_empty() {
            return None;
        }
        let summary = lock(&session.summary);
        if summary.archived {
            return None;
        }
        let settings = lock(&session.settings);
        let binding = match &admission.governed_memory {
            Some(route) => {
                #[cfg(feature = "reliquary")]
                {
                    let login = admission.verified_login.as_ref()?;
                    self.check_protected(route, login, reliquary_governance::Permission::CaptureTurn).ok()?;
                    if settings.governed_memory.as_ref() != Some(route) { return None; }
                    settings.memory_binding.clone().unwrap_or_else(|| CaptureBinding {
                        profile_id: route.profile.to_string(), principal_id:"governed".into(),
                        rel_id:route.owner.to_string(), phy_id:"governed".into(), project_id:summary.project_id.clone(),
                    })
                }
                #[cfg(not(feature = "reliquary"))]
                { let _ = route; return None; }
            }
            None => settings.memory_binding.clone()?,
        };
        drop(settings);
        let committed_ns = chrono::Utc::now()
            .timestamp_nanos_opt()?
            .max(admission.admitted_ns);
        let mut capture = PendingMemoryCapture::new(
            &binding,
            &summary.id,
            &admission.id,
            admission.generation,
            index,
            admission.admitted_ns,
            committed_ns,
            turn,
        )
        .ok()?
        .with_reasoning_summaries(turn, reasoning_summaries)
        .ok()?;
        capture.memory_retention = lock(&session.view).authority.receipts.iter()
            .find(|row| row.id == admission.id && row.generation == admission.generation)
            .and_then(|row| row.memory_retention);
        let config = lock(&session.config);
        let has_credentials = config.credential_values().next().is_some();
        if has_credentials
            && capture
                .verified_rows(turn)
                .ok()?
                .iter()
                .any(|row| config.contains_credential(&row.content))
        {
            return None;
        }
        if has_credentials
            && capture.verified_echo(turn).ok()?.iter().any(|event| {
                [&event.content, &event.name, &event.correlation_id]
                    .iter()
                    .any(|value| config.contains_credential(value))
            })
        {
            return None;
        }
        Some(capture)
    }

    pub(super) async fn run_memory_capture(self: Arc<Self>) {
        let mut interval = tokio::time::interval(Duration::from_secs(5));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _ = self.shutdown.cancelled() => break,
                _ = self.memory.wake.notified() => {},
                _ = interval.tick() => {},
            }
            self.memory_capture_pass().await;
        }
        let slot = self.memory.clone();
        let _ = tokio::task::spawn_blocking(move || slot.shutdown()).await;
    }

    async fn memory_capture_pass(self: &Arc<Self>) {
        let owner = self.clone();
        let summaries = match tokio::task::spawn_blocking(move || -> Result<_> {
            let governed = owner.requires_governed_memory()?;
            let snapshot = owner.library.catalog_snapshot()?;
            let pending = snapshot.pending_memory_deletions().to_vec();
            if governed {
                if owner.memory.any_active() { owner.memory.shutdown(); }
            } else {
                let projects = snapshot.projects().to_vec();
                owner.memory.refresh_projects_from(false, || Ok(projects))?;
            }
            for id in &pending {
                if owner
                    .terminal_memory_source_for(id, snapshot.memory_deletion_source(id))
                    .unwrap_or(false)
                {
                    owner.library.acknowledge_memory_deletion(id)?;
                }
            }
            let summaries = snapshot.authority_sessions();
            if !governed {
                // Chats deleted before deletions were journaled have only their fence.
                let unfinished = owner.memory.with_selected(|memory| memory.unfinished_removals());
                for id in unfinished.transpose()?.unwrap_or_default() {
                    if !pending.contains(&id) && snapshot.session(&id).is_none() {
                        let _ = owner
                            .memory
                            .with_selected(|memory| memory.terminal_source(&id, &owner.provider()));
                    }
                }
            }
            Ok(summaries
                .into_iter()
                .filter(|summary| match Settings::read(&summary.directory) {
                    Ok(settings) => {
                        settings.memory_binding.is_some() || settings.governed_memory.is_some()
                    }
                    Err(_error) => {
                        #[cfg(test)]
                        eprintln!("Could not advance test memory capture: {_error:#}");
                        false
                    }
                })
                .collect::<Vec<_>>())
        })
        .await
        {
            Ok(Ok(summaries)) => summaries,
            _ => return,
        };
        for summary in summaries {
            if self.shutdown.is_cancelled() {
                break;
            }
            self.process_memory_summary(summary).await;
        }
    }

    async fn process_memory_summary(self: &Arc<Self>, summary: SessionSummary) {
        let config = self
            .sessions
            .lock()
            .await
            .get(&summary.id)
            .map(|session| lock(&session.config).clone())
            .unwrap_or_else(|| self.provider());
        let owner = self.clone();
        let library = self.library.clone();
        let id = summary.id.clone();
        let staged = tokio::task::spawn_blocking(move || -> Result<_> {
            let summary = library.session_current(&id)?;
            let Some(record) = read_committed(&summary)? else {
                return Ok(None);
            };
            let Some(authority) = record.authority.as_ref() else {
                return Ok(None);
            };
            #[cfg(feature = "reliquary")]
            if owner.governed_memory_selected()? {
                return Ok(owner
                    .stage_protected_next(&summary, &record.history, authority)?
                    .map(|outcome| (summary, outcome)));
            }
            let Some(slot) = owner.native_slot_for(&summary)? else { return Ok(None) };
            let outcome = slot
                .with_selected(|memory| {
                    stage_next(
                        memory.as_ref(),
                        &summary,
                        &record.history,
                        authority,
                        &config,
                        library.root(),
                    )
                })
                .transpose()?
                .flatten();
            Ok(outcome.map(|outcome| (summary, outcome)))
        })
        .await;
        let Ok(Ok(Some((summary, outcome)))) = staged else {
            #[cfg(test)]
            if let Ok(Err(error)) = staged {
                eprintln!("Could not advance test memory capture: {error:#}");
            }
            return;
        };

        // Serialize receipt installation with catalog moves, including
        // the short-lived writer for a closed session.
        let _order = self.catalog_edits.lock().await;
        if memory_move::pending(&summary.directory).unwrap_or(true) {
            return;
        }
        // Re-read the owner after staging. If it is live, the receipt
        // merges into the latest authority under the same mutex as admission.
        let sessions = self.sessions.lock().await;
        let persisted = if let Some(session) = sessions.get(&summary.id).cloned() {
            drop(sessions);
            let library = self.library.clone();
            let id = summary.id.clone();
            tokio::task::spawn_blocking(move || -> Result<()> {
                library.session_current(&id)?;
                let mut view = lock(&session.view);
                let mut next = view.authority.clone();
                install_source_update(&mut next, outcome)?;
                next.persist(&session.writer, None)?;
                view.authority = next;
                Ok(())
            })
            .await
        } else {
            // Briefly acquire the native writer while the session map
            // fences a concurrent open. Root staging has already finished.
            let library = self.library.clone();
            let id = summary.id.clone();
            let directory = summary.directory.clone();
            let Ok((writer, _)) = (|| {
                library.session_current(&id)?;
                ConversationWriter::open(&directory)
            })() else {
                return;
            };
            drop(sessions);
            tokio::task::spawn_blocking(move || -> Result<()> {
                let value = writer.authority().context("Committed memory authority was removed")?;
                let mut authority: Authority = serde_json::from_value(value)?;
                install_source_update(&mut authority, outcome)?;
                authority.persist(&writer, None)
            })
            .await
        };
        if matches!(persisted, Ok(Ok(()))) {
            // A saved update can unblock the next transition or receipt.
            // Failed attempts still wait for an external wake or the retry poll.
            self.memory.wake.notify_one();
        }
    }
}

pub(super) fn read_committed(summary: &SessionSummary) -> Result<Option<CommittedRecord>> {
    let settings = Settings::read(&summary.directory)?;
    if settings.memory_binding.is_none() && settings.governed_memory.is_none() {
        return Ok(None);
    }
    CommittedRecord::read(&summary.directory)
}

impl CommittedRecord {
    pub(super) fn read(directory: &Path) -> Result<Option<Self>> {
        mercury_engine::saved_conversation(directory)?.map(|(history, authority)| {
            Ok(Self { history, authority: authority.map(serde_json::from_value).transpose()? })
        }).transpose()
    }
}

#[cfg(feature = "reliquary")]
impl Shared {
    pub(super) async fn read_protected_source(
        self: &Arc<Self>, params: &Value, peer: &Peer,
    ) -> RpcResult {
        use mercury_reliquary_plugin::GovernedRelOperation;
        use reliquary_governance::{AccessRequest, Permission};
        let id = required_string(params, "session_id")?.to_owned();
        let admission = required_string(params, "admission_id")?.to_owned();
        let login = peer.verified_identity.clone().ok_or_else(teams::denied)?;
        let owner = self.clone();
        let member = peer.member;
        let _order = self.catalog_edits.lock().await;
        tokio::task::spawn_blocking(move || {
            let summary = owner.library.session(&id).map_err(|_| teams::denied())?;
            if let Some(actor) = member {
                owner.authorize_member_session(&actor, &summary, &["view_session"])?;
            }
            let settings = Settings::read(&summary.directory).map_err(RpcError::internal)?;
            let current = owner.protected_route(&summary, settings.memory_binding.as_ref())
                .map_err(|_| teams::denied())?.ok_or_else(teams::denied)?;
            let record = read_record(&summary.directory).map_err(RpcError::internal)?;
            let authority = record.authority.ok_or_else(teams::denied)?;
            if authority.source_rewinds.iter().any(|change| !change.acknowledged) {
                return Err(RpcError::new(4001, "memory_capture_pending", "The source change is awaiting protected publication"));
            }
            let receipt = authority.receipts.iter().find(|receipt| receipt.id == admission && receipt.status == "terminal")
                .ok_or_else(teams::denied)?;
            let marker = receipt.capture.as_ref().filter(|mark| mark.receipt.is_some() && Some(mark.turn_index) == receipt.turn_index)
                .ok_or_else(teams::denied)?;
            if !authority.moved_capture(receipt.generation) {
                let relay = marker
                    .binding
                    .rel_id
                    .parse::<reliquary_governance::RelOwnerId>()
                    .map_err(|_| teams::denied())?;
                if relay != current.owner {
                    return Err(teams::denied());
                }
            } else if authority
                .source_moves
                .last()
                .and_then(|m| m.protected.as_ref())
                != Some(&current)
            {
                return Err(teams::denied());
            }
            let head = authority.current_source_head().ok_or_else(teams::denied)?;
            let turn = record.history.turns.get(marker.turn_index).ok_or_else(teams::denied)?;
            let rows = marker.verified_rows(turn).map_err(RpcError::internal)?;
            let start = rows.first().ok_or_else(teams::denied)?.message_uid.clone();
            let end = rows.last().ok_or_else(teams::denied)?.message_uid.clone();
            let (catalog, actor) = owner.governed_actor(&current, &login).map_err(|_| teams::denied())?;
            let mut requests = vec![current.request(Permission::ReadArchive), current.request(Permission::ReadEcho)];
            if member.is_some() {
                requests.push(AccessRequest::Scope { scope: current.scope, permission: Permission::ViewSession });
            }
            let revision = catalog.authorize(&actor, &requests).map_err(|_| teams::denied())?;
            let result = owner.operate_protected(&current, &login, GovernedRelOperation::ReadCopiedSource {
                conversation:id, source_identity:current.source_identity(), source_head:head,
                start_message:start, end_message:end,
            }).map_err(|_| teams::denied())?;
            let sources = CaptureSources(owner.library.clone());
            if sources.copied_source_change_pending(&summary.id).map_err(|_| teams::denied())?
                || owner.library.session(&summary.id).is_err()
                || !owner.auth.verified_login_is_live(&login)
            {
                return Err(teams::denied());
            }
            catalog.with_authorized_publication(&actor, &requests, |current| {
                if current == revision { Ok(result) } else { Err(teams::denied()) }
            }).map_err(|_| teams::denied())?
        }).await.map_err(RpcError::internal)?
    }

    fn stage_protected_next(
        &self,
        summary: &SessionSummary,
        history: &History,
        authority: &Authority,
    ) -> Result<Option<SourceUpdate>> {
        use mercury_reliquary_plugin::{ProductError, ProductErrorKind};
        let settings = Settings::read(&summary.directory)?;
        let Some(route) = settings.governed_memory.as_ref() else { return Ok(None) };
        ensure!(self.protected_route(summary, settings.memory_binding.as_ref())?.as_ref() == Some(route),
            "Committed source owner is unavailable");
        let latest_rewind = authority.source_rewinds.iter().rev().find(|row| row.acknowledged);
        if let Some(rewind) = authority.source_rewinds.iter().find(|row| !row.acknowledged) {
            let protected = rewind.protected.as_ref().filter(|source| &source.route == route)
                .context("Protected source rewind is waiting for a verified actor")?;
            let head = rewind.preceding_head.or(latest_rewind.and_then(|row| row.resulting_head));
            let resulting_head = match (head, rewind.removed_message_uids.is_empty()) {
                (Some(head), false) => self.change_protected_source(protected, &summary.id, head,
                    &rewind.event_id, rewind.last_surviving_message_uid.as_deref(), false)?,
                _ => head,
            };
            return Ok(Some(SourceUpdate::Rewind { event_id:rewind.event_id.clone(), resulting_head }));
        }
        if let Some(m) = authority
            .source_moves
            .iter()
            .find(|m| m.work.is_some() && m.protected.is_some())
        {
            let source = m.work.as_ref().unwrap().source_work;
            let target = if source {
                m.from_protected.as_ref()
            } else {
                m.protected.as_ref()
            }
            .context("Missing protected move owner")?;
            let login = m
                .actor
                .as_ref()
                .and_then(|login| self.auth.current_verified_login(login))
                .context("Move is waiting for the verified account")?;
            let result = self.operate_protected(
                target,
                &login,
                mercury_reliquary_plugin::GovernedRelOperation::ResumeMove {
                    conversation: summary.id.clone(),
                    move_id: m.id.clone(),
                    source_identity: target.source_identity(),
                },
            )?;
            ensure!(result["move_id"] == m.id, "Protected move owner changed");
            return Ok((result["ready"] == true).then(|| SourceUpdate::Moved(m.id.clone(), source)));
        }
        for admission in &authority.receipts {
            let Some(marker) = &admission.capture else {
                continue;
            };
            if let Some(m) = authority.source_moves.last()
                && admission.generation <= m.generation
                && marker.receipt.is_some()
                && !marker.settled
                && marker
                    .receipt
                    .as_ref()
                    .is_some_and(|r| r.source_sha256 != m.head)
            {
                return Ok(Some(SourceUpdate::Capture(
                    marker.clone(),
                    CaptureUpdate::Settled,
                )));
            }
            if marker.receipt.is_some()
                && (marker.settled
                    || (admission.governed_memory.as_ref() != Some(route)
                        && !authority.source_moves.last().is_some_and(|m| {
                            admission.generation > m.generation
                                && admission.generation <= m.admitted_through
                        })))
            {
                continue;
            }
            let previous = protected_capture_predecessor(authority, admission.generation);
            let mut redirected;
            let admission = if authority.source_moves.last().is_some_and(|m| {
                admission.generation > m.generation
                    && admission.generation <= m.admitted_through
                    && m.protected.as_ref() == Some(route)
            }) {
                redirected = admission.clone();
                redirected.governed_memory = Some(route.clone());
                &redirected
            } else {
                admission
            };
            let mut redirect_marker;
            let input = if authority.source_moves.last().is_some_and(|m| {
                admission.generation > m.generation && admission.generation <= m.admitted_through
            }) {
                redirect_marker = marker.clone();
                let mut binding = marker.binding.clone();
                binding.project_id = summary.project_id.clone();
                binding.rel_id = route.owner.to_string();
                redirect_marker.receipt = None;
                redirect_marker = redirect_marker.staging_after_move(
                    history
                        .turns
                        .get(marker.turn_index)
                        .context("Missing admitted turn")?,
                    &binding,
                    marker.memory_retention,
                )?;
                redirect_marker.receipt = marker.receipt.clone();
                &redirect_marker
            } else {
                marker
            };
            let result = self
                .advance_protected_capture(summary, route, history, admission, input, previous)
                .map(|update| match update {
                    Some(SourceUpdate::Capture(_, change)) => {
                        Some(SourceUpdate::Capture(marker.clone(), change))
                    }
                    other => other,
                });
            // Older gateways could mark an open import settled. Reconcile the
            // saved predecessor if the service refuses to extend that head.
            if marker.receipt.is_none()
                && let Err(error) = &result
                && error.downcast_ref::<ProductError>().is_some_and(|e| e.kind() == ProductErrorKind::Conflict)
                && let Some(head) = previous
                && let Some((prior, saved)) = authority.receipts.iter().rev().find_map(|prior| {
                    let saved = prior.capture.as_ref()?;
                    (prior.governed_memory.as_ref() == Some(route)
                        && saved.receipt.as_ref()?.source_sha256 == head).then_some((prior, saved))
                })
            {
                let anchor = protected_capture_predecessor(authority, prior.generation);
                if self.advance_protected_capture(summary, route, history, prior, saved, anchor)?.is_none() {
                    return Ok(None);
                }
            }
            return result;
        }
        Ok(None)
    }

    fn advance_protected_capture(
        &self,
        summary: &SessionSummary,
        route: &governed_memory::ProtectedRoute,
        history: &History,
        admission: &Receipt,
        marker: &PendingMemoryCapture,
        previous: Option<[u8; 32]>,
    ) -> Result<Option<SourceUpdate>> {
        use mercury_reliquary_plugin::{GovernedRelOperation, copied_turn_payload};
        use reliquary_governance::{AccessRequest, Permission};

        ensure!(
            admission.governed_memory.as_ref() == Some(route)
                && admission.status == "terminal"
                && marker.session_id == summary.id
                && marker.admission_id == admission.id
                && marker.generation == admission.generation
                && Some(marker.turn_index) == admission.turn_index
                && marker
                    .binding
                    .rel_id
                    .parse::<reliquary_governance::RelOwnerId>()
                    .ok()
                    == Some(route.owner),
            "Committed protected source marker changed"
        );
        let login = admission
            .verified_login
            .as_ref()
            .and_then(|login| self.auth.current_verified_login(login))
            .context("Protected source is waiting for its verified account")?;
        if marker.receipt.is_none() && !marker.staging {
            if summary.archived || source_ended(&summary.directory) {
                return Ok(None);
            }
            return Ok(Some(SourceUpdate::Capture(
                marker.clone(),
                CaptureUpdate::Staging,
            )));
        }
        let turn = history
            .turns
            .get(marker.turn_index)
            .context("Captured turn no longer exists")?;
        let (catalog, actor) = self.governed_actor(route, &login)?;
        let can_attribute = actor.phy().is_some_and(|owner| {
            catalog
                .authorize(
                    &actor,
                    &[AccessRequest::Phy {
                        owner,
                        permission: Permission::OperatePhy,
                    }],
                )
                .is_ok()
        });
        let verified_user_message =
            if can_attribute && admission.group.as_ref().is_none_or(|speaker| speaker.first) {
                marker
                    .verified_rows(turn)?
                    .into_iter()
                    .find(|row| row.role == "user")
                    .map(|row| row.message_uid)
            } else {
                None
            };
        // Archive attribution uses the copy namespace's principal, including legacy Bot copies.
        let source_principal = route.source_identity.as_ref().map_or_else(
            || format!("governed:{}", route.profile),
            |source| source.principal.clone(),
        );
        let (messages, echo) = copied_turn_payload(
            marker,
            turn,
            verified_user_message
                .as_deref()
                .map(|uid| (uid, source_principal.as_str())),
        )?;
        let result = self.operate_protected(
            route,
            &login,
            GovernedRelOperation::Capture {
                conversation: marker.session_id.clone(),
                source_identity: route.source_identity(),
                source_revision: Some(format!("generation-{}", marker.generation)),
                previous,
                messages,
                echo,
                verified_user_message,
            },
        )?;
        let completed = result["already_completed"]
            .as_bool()
            .context("Missing protected import status")?;
        let receipt =
            serde_json::from_value(result).context("Invalid protected capture receipt")?;
        if let Some(saved) = &marker.receipt {
            ensure!(saved == &receipt, "Protected capture receipt changed");
            // Replaying Capture can start the accepted import after a competing PHY
            // lease is released. Its source head is usable only after completion.
            return Ok(
                completed.then(|| SourceUpdate::Capture(marker.clone(), CaptureUpdate::Settled))
            );
        }
        Ok(Some(SourceUpdate::Capture(
            marker.clone(),
            CaptureUpdate::Staged(receipt),
        )))
    }

    fn change_protected_source(
        &self, actor: &ProtectedSourceActor, session: &str, head: [u8; 32],
        event: &str, surviving: Option<&str>, delete: bool,
    ) -> Result<Option<[u8; 32]>> {
        use mercury_reliquary_plugin::GovernedRelOperation;
        let login = self.auth.current_verified_login(&actor.login).context("Protected source is waiting for its verified account")?;
        let result = self.operate_protected(&actor.route, &login, GovernedRelOperation::ChangeSource {
            conversation:session.to_owned(), source_identity:actor.route.source_identity(),
            preceding_head:head, event_id:event.to_owned(),
            last_surviving_message:surviving.map(str::to_owned), delete,
        })?;
        ensure!(result["event_id"] == event, "Invalid protected source change receipt");
        serde_json::from_value(result["resulting_head_sha256"].clone()).context("Invalid protected source head")
    }
}

/// A surviving import must replay against its original parent, even when a
/// later rewind now identifies the import itself as the surviving head.
#[cfg(feature = "reliquary")]
fn protected_capture_predecessor(authority: &Authority, generation: u64) -> Option<[u8; 32]> {
    let rewind = authority.source_rewinds.iter().rev()
        .find(|cut| cut.acknowledged && cut.generation < generation && cut.generation > authority.move_generation());
    authority.receipts.iter().rev()
        .filter(|row| row.generation < generation && row.generation > authority.move_generation()
            && rewind.is_none_or(|cut| row.generation > cut.surviving_capture_generation))
        .find_map(|row| Some(row.capture.as_ref()?.receipt.as_ref()?.source_sha256))
        .or_else(|| rewind.and_then(|cut| cut.resulting_head))
        .or_else(|| authority.source_moves.last().map(|m|m.head))
}

impl Shared {
    /// Establish the current head locally. Multiple unstarted turns remain in
    /// the transcript behind the one open import and follow its new binding.
    pub(super) fn stage_before_move(
        &self,
        summary: &SessionSummary,
        history: &History,
        authority: &mut Authority,
        writer: &ConversationWriter,
        selected: &profile_memory::Selected,
        protected: bool,
    ) -> Result<()> {
        loop {
            let rewinding = authority.source_rewinds.iter().any(|r| !r.acknowledged);
            if !rewinding {
                let next = authority
                    .receipts
                    .iter()
                    .filter_map(|r| r.capture.as_ref())
                    .find(|m| !m.settled || m.receipt.is_none());
                if next.is_none_or(|m| m.receipt.is_some())
                    || authority.source_moves.iter().any(|m| m.work.is_some())
                {
                    return Ok(());
                }
            }
            let update = if protected {
                #[cfg(feature = "reliquary")]
                {
                    self.stage_protected_next(summary, history, authority)?
                }
                #[cfg(not(feature = "reliquary"))]
                {
                    anyhow::bail!("Protected owner unavailable")
                }
            } else {
                let memory = selected
                    .native
                    .as_deref()
                    .context("Memory owner unavailable")?;
                stage_next(
                    memory,
                    summary,
                    history,
                    authority,
                    &self.provider(),
                    self.library.root(),
                )?
            }
            .context("Committed capture or rewind could not be staged")?;
            install_source_update(authority, update)?;
            authority.persist(writer, None)?;
        }
    }
}

fn stage_next(
    memory: &dyn MemoryStore,
    summary: &SessionSummary,
    history: &History,
    authority: &Authority,
    config: &Config,
    home: &std::path::Path,
) -> Result<Option<SourceUpdate>> {
    if !matches!(summary.source, mercury_library::SessionSource::Native) {
        return Ok(None);
    }
    let Some(binding) = Settings::read(&summary.directory)?.memory_binding else {
        return Ok(None);
    };
    // An archive made directly by the desktop app left a fence without the marker.
    let ended = source_ended(&summary.directory);
    if (ended || authority.receipts.iter().any(|row| row.capture.is_some()))
        && !release_legacy_archive_fence(memory, &binding, summary, history, authority)?
    {
        return Ok(None);
    }
    if ended {
        match fs::remove_file(summary.directory.join(ENDED)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    let latest_rewind = authority
        .source_rewinds
        .iter()
        .rev()
        .find(|row| row.acknowledged);
    if let Some(rewind) = authority
        .source_rewinds
        .iter()
        .find(|row| !row.acknowledged)
    {
        let resulting_head = match rewind
            .preceding_head
            .or(latest_rewind.and_then(|row| row.resulting_head))
        {
            Some(head) if !rewind.removed_message_uids.is_empty() => Some(memory.rewind_source(
                &binding,
                &summary.id,
                &rewind.event_id,
                head,
                rewind.last_surviving_message_uid.as_deref(),
                config,
            )?),
            head => head,
        };
        return Ok(Some(SourceUpdate::Rewind {
            event_id: rewind.event_id.clone(),
            resulting_head,
        }));
    }
    if let Some(m) = authority
        .source_moves
        .iter()
        .find(|m| m.work.is_some() && m.protected.is_none())
    {
        let work = m.work.as_ref().unwrap();
        let source = work.source_work;
        let target = if source {
            m.from.as_ref()
        } else {
            m.binding.as_ref()
        }
        .context("Missing move work owner")?;
        let route = authority
            .receipts
            .iter()
            .rev()
            .find(|r| r.generation <= m.generation && r.capture.is_some())
            .context("Missing original capture")?
            .bound_route(home, config.clone())?;
        return Ok(memory
            .resume_move(
                target,
                if source { None } else { work.work_phy },
                &m.id,
                &route,
            )?
            .then(|| SourceUpdate::Moved(m.id.clone(), source)));
    }
    let mut previous = authority
        .move_head_after_rewinds()
        .or_else(|| latest_rewind.and_then(|row| row.resulting_head));
    let surviving_capture_generation =
        latest_rewind.map_or(0, |row| row.surviving_capture_generation);
    for admission in &authority.receipts {
        let Some(marker) = &admission.capture else {
            continue;
        };
        if let Some(moved) = authority.source_moves.last()
            && admission.generation <= moved.generation
        {
            ensure!(
                moved.binding.as_ref() == Some(&binding)
                    && marker.session_id == summary.id
                    && marker.receipt.is_some(),
                "Moved capture does not match its accepted transfer"
            );
            if !marker.settled {
                if marker
                    .receipt
                    .as_ref()
                    .is_some_and(|r| r.source_sha256 == moved.head)
                {
                    let route = admission.bound_route(home, config.clone())?;
                    if !memory.ensure_processing_on_route(
                        &binding,
                        &summary.id,
                        marker.receipt.as_ref().unwrap(),
                        &route,
                    )? {
                        return Ok(None);
                    }
                }
                return Ok(Some(SourceUpdate::Capture(
                    marker.clone(),
                    CaptureUpdate::Settled,
                )));
            }
            continue;
        }
        // A surviving copy that was not processed yet still has to be.
        if latest_rewind.is_some()
            && admission.generation <= surviving_capture_generation
            && marker.settled
        {
            continue;
        }
        let redirected = authority.source_moves.last().is_some_and(|m| {
            m.binding.as_ref() == Some(&binding) && admission.generation <= m.admitted_through
        });
        ensure!(
            (marker.binding == binding || redirected)
                && marker.session_id == summary.id
                && marker.admission_id == admission.id
                && marker.generation == admission.generation
                && Some(marker.turn_index) == admission.turn_index
                && admission.status == "terminal",
            "saved memory capture does not match the native admission"
        );
        let turn = history
            .turns
            .get(marker.turn_index)
            .context("memory capture has no native turn")?;
        marker.verified_rows(turn)?;
        if let Some(receipt) = &marker.receipt {
            if !marker.settled {
                let route = admission.bound_route(home, config.clone())?;
                return Ok(memory
                    .ensure_processing_on_route(&binding, &summary.id, receipt, &route)?
                    .then(|| SourceUpdate::Capture(marker.clone(), CaptureUpdate::Settled)));
            }
            previous = Some(receipt.source_sha256);
        } else {
            if !marker.staging {
                if summary.archived
                    || !release_legacy_archive_fence(memory, &binding, summary, history, authority)?
                {
                    return Ok(None);
                }
                return Ok(Some(SourceUpdate::Capture(
                    marker.clone(),
                    CaptureUpdate::Staging,
                )));
            }
            let staging;
            let input = if redirected && marker.binding != binding {
                let retention = marker
                    .memory_retention
                    .map(|r| -> Result<_> {
                        let key = mercury_engine::memory_capture::retention_turn_key(
                            &marker.session_id,
                            &marker.admission_id,
                            marker.generation,
                        );
                        let mut next = memory
                            .prepare_memory_retention(&binding, key)?
                            .context("Retention owner unavailable")?;
                        next.request_id = r.request_id;
                        Ok(next)
                    })
                    .transpose()?;
                staging = marker.staging_after_move(turn, &binding, retention)?;
                &staging
            } else {
                marker
            };
            let receipt = memory.stage(input, turn, previous)?;
            return Ok(Some(SourceUpdate::Capture(
                marker.clone(),
                CaptureUpdate::Staged(receipt),
            )));
        }
    }
    Ok(None)
}

fn release_legacy_archive_fence(
    memory: &dyn MemoryStore,
    binding: &CaptureBinding,
    summary: &SessionSummary,
    history: &History,
    authority: &Authority,
) -> Result<bool> {
    for capture in authority
        .receipts
        .iter()
        .filter_map(|row| row.capture.as_ref())
    {
        if let Some(receipt) = &capture.receipt {
            let turn = history
                .turns
                .get(capture.turn_index)
                .context("copied turn is unavailable")?;
            let rows = capture.verified_rows(turn)?;
            return memory.release_legacy_archive_fence(
                binding,
                &summary.id,
                rows.first().map(|row| (receipt, row.message_uid.as_str())),
            );
        }
    }
    memory.release_legacy_archive_fence(binding, &summary.id, None)
}

enum SourceUpdate {
    Moved(String, bool),
    Capture(PendingMemoryCapture, CaptureUpdate),
    Rewind {
        event_id: String,
        resulting_head: Option<[u8; 32]>,
    },
}

fn install_source_update(authority: &mut Authority, update: SourceUpdate) -> Result<()> {
    match update {
        SourceUpdate::Moved(id, source) => {
            let row = authority
                .source_moves
                .iter_mut()
                .find(|m| m.id == id)
                .context("Move was removed")?;
            if let Some(work) = row.work.as_mut() {
                if source {
                    work.source_work = false;
                } else {
                    work.destination_work = false;
                }
                if !work.source_work && !work.destination_work {
                    row.work = None;
                }
            }
            Ok(())
        }
        SourceUpdate::Capture(marker, update) => install_capture_update(authority, &marker, update),
        SourceUpdate::Rewind {
            event_id,
            resulting_head,
        } => {
            let pending = authority
                .source_rewinds
                .iter_mut()
                .find(|row| !row.acknowledged)
                .filter(|row| row.event_id == event_id)
                .context("committed rewind changed")?;
            pending.acknowledged = true;
            pending.resulting_head = resulting_head;
            Ok(())
        }
    }
}

enum CaptureUpdate {
    Staging,
    Staged(mercury_engine::memory_capture::CaptureReceipt),
    Settled,
}

fn install_capture_update(
    authority: &mut Authority,
    marker: &PendingMemoryCapture,
    update: CaptureUpdate,
) -> Result<()> {
    let saved = authority
        .receipts
        .iter_mut()
        .find(|admission| admission.id == marker.admission_id)
        .and_then(|admission| admission.capture.as_mut())
        .context("committed memory marker was removed")?;
    ensure!(
        saved == marker,
        "committed memory marker changed during staging"
    );
    match update {
        CaptureUpdate::Staging => saved.staging = true,
        CaptureUpdate::Staged(receipt) => {
            saved.receipt = Some(receipt);
            saved.staging = false;
        }
        CaptureUpdate::Settled => saved.settled = true,
    }
    Ok(())
}

const ENDED: &str = "gateway-memory-ended";

/// Keep the terminal capture fence even when the plugin is disabled.
pub(super) fn source_ended(directory: &Path) -> bool {
    directory.join(ENDED).try_exists().unwrap_or(true)
}

impl Shared {
    fn terminal_memory_source(&self, id: &str) -> Result<bool> {
        let deletion = self.library.memory_deletion_source(id)?;
        self.terminal_memory_source_for(id, deletion)
    }

    fn terminal_memory_source_for(
        &self,
        id: &str,
        deletion: mercury_library::MemoryDeletionSource,
    ) -> Result<bool> {
        #[cfg(feature = "reliquary")]
        if let Some(protected) = deletion.protected {
            if !self.governed_memory_selected()? { return Ok(false); }
            let deletion: ProtectedDeletion = serde_json::from_value(protected)?;
            if let Some(head) = deletion.preceding_head {
                self.change_protected_source(&deletion.actor, id, head, &format!("delete-{id}"), None, true)?;
            }
            return Ok(true);
        }
        if self.requires_governed_memory()? {
            return Ok(false);
        }
        let Some(slot) = self.memory.slot_for_audience(deletion.roster.as_ref())? else { return Ok(false) };
        Ok(slot.with_selected(|memory| memory.terminal_source(id, &self.provider())).transpose()?.unwrap_or(false))
    }

    pub(super) async fn deliver_memory_deletion(
        self: &Arc<Self>,
        session_id: &str,
    ) -> Result<bool> {
        let shared = self.clone();
        let session_id = session_id.to_owned();
        tokio::task::spawn_blocking(move || -> Result<bool> {
            if !shared
                .library
                .pending_memory_deletions()?
                .contains(&session_id)
            {
                return Ok(true);
            }
            let synced = shared.terminal_memory_source(&session_id)?;
            if synced {
                shared.library.acknowledge_memory_deletion(&session_id)?;
            }
            Ok(synced)
        })
        .await?
    }
}

pub(super) struct CaptureSources(pub Library);

fn eligible_source(summary: &SessionSummary, binding: Option<&CaptureBinding>) -> bool {
    !summary.archived
        && !source_ended(&summary.directory)
        && matches!(summary.source, SessionSource::Native)
        && binding.is_none_or(|binding| summary.project_id == binding.project_id)
}

impl MemorySources for CaptureSources {
    fn check_session(&self, session_id: &str, binding: &CaptureBinding) -> Result<()> {
        use mercury_engine::settings::{MemoryProvider, ProfileSettings};
        let summary = self.0.session(session_id)?;
        let profile = match self.0.active_roster_audience(&summary)? {
            Some(mercury_library::RosterAudience::Bot { profile_name, .. }) => self.0.bot_profile(&profile_name)?,
            Some(mercury_library::RosterAudience::Group { .. }) => anyhow::bail!("Group memory uses its registered protected owner"),
            None => self.0.root().to_owned(),
        };
        let settings = ProfileSettings::load(&profile)?;
        ensure!(
            settings.memory_tool
                && settings.memory_provider.resolve(true) == MemoryProvider::Reliquary,
            "Native memory is disabled"
        );
        ensure!(
            eligible_source(&summary, Some(binding))
                && Settings::read(&summary.directory)?.memory_binding.as_ref() == Some(binding),
            "Native session binding is unavailable"
        );
        Ok(())
    }

    fn check_ego_session(&self, session_id: &str, binding: Option<&CaptureBinding>) -> Result<()> {
        let summary = self.0.session(session_id)?;
        ensure!(
            summary.bot.is_none() && eligible_source(&summary, binding)
                && Settings::read(&summary.directory)?.memory_binding.as_ref() == binding,
            "Native Ego session binding is unavailable"
        );
        Ok(())
    }

    fn copied_source_change_pending(&self, session_id: &str) -> Result<bool> {
        if self
            .0
            .pending_memory_deletions()?
            .iter()
            .any(|id| id == session_id)
        {
            return Ok(true);
        }
        let Ok(summary) = self.0.session(session_id) else {
            return Ok(false);
        };
        Ok(read_committed(&summary)?
            .and_then(|record| record.authority)
            .is_some_and(|authority| {
                authority
                    .source_rewinds
                    .iter()
                    .any(|change| !change.acknowledged)
            }))
    }
}

#[cfg(test)]
#[path = "memory_capture_tests.rs"]
mod tests;

impl Authority {
    /// Never reuse row IDs cached by Show all or Copy. If a later rewind cuts
    /// past an earlier gap, both sets of retired IDs precede the next new turn.
    pub(super) fn transcript_gaps(&self) -> BTreeMap<usize, usize> {
        let mut gaps = BTreeMap::new();
        let mut boundary = usize::MAX;
        for rewind in self.source_rewinds.iter().rev() {
            boundary = boundary.min(rewind.kept_turns);
            *gaps.entry(boundary).or_default() += rewind.removed_rows;
        }
        gaps
    }

    pub(super) fn moved_capture(&self, generation: u64) -> bool {
        self.source_moves
            .last()
            .is_some_and(|m| generation <= m.generation.max(m.admitted_through))
    }

    pub(super) fn move_generation(&self) -> u64 {
        self.source_moves.last().map_or(0, |m| m.generation)
    }

    fn move_head_after_rewinds(&self) -> Option<[u8; 32]> {
        self.source_moves.last().filter(|m| self.source_rewinds.last().is_none_or(|r|r.generation <= m.generation)).map(|m|m.head)
    }

    pub(super) fn current_source_head(&self) -> Option<[u8; 32]> {
        let rewind=self.source_rewinds.iter().rev().find(|r| r.acknowledged && r.generation>self.move_generation());
        let after=self.move_generation().max(rewind.map_or(0, |r|r.generation));
        self.receipts.iter().rev().filter(|r|r.generation>after)
            .find_map(|r|Some(r.capture.as_ref()?.receipt.as_ref()?.source_sha256))
            .or_else(||rewind.and_then(|r|r.resulting_head))
            .or_else(||self.source_moves.last().map(|m|m.head))
    }

    pub(super) fn unsettled_source(&self) -> bool {
        self.source_rewinds.iter().any(|r|!r.acknowledged) ||
            self.receipts.iter().any(|r|r.capture.as_ref().is_some_and(|c| !c.settled || c.receipt.is_none()))
    }
}
