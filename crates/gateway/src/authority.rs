//! Durable admission and ordered execution for a gateway-owned session.
use super::*;
mod group;
mod background;
mod batch;
pub(crate) use background::Submitter;
pub(super) use batch::Claim;
mod recovery;
mod prompt_hooks;
mod receipt;
pub(crate) use prompt_hooks::RoutedSubmissions;
pub(super) use receipt::Receipt;
use group::GroupMember;
use crate::peer_routes::{
    PeerAdmission, PeerIdentity, PeerRouteGrant, RouteHandoff, SessionRoute,
    initial_route_generation, is_initial_route_generation,
};
use super::session_loop::{LoopMutation, LoopOccurrence, LoopState};


enum QueueClaimSource<'a> {
    Connector,
    NativeWake(Option<&'a Peer>),
    Worker,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct ChannelExecution {
    pub tools: bool,
    pub interactive: bool,
    #[serde(skip)]
    pub model: Option<String>,
    #[serde(skip)]
    pub provider: Option<Config>,
    #[serde(skip)]
    pub provider_group: Option<String>,
    #[serde(skip)]
    pub model_route_pinned: bool,
    #[serde(skip)]
    pub policy: mercury_engine::ChannelTurnPolicy,
    #[serde(skip)]
    pub first_tool_feedback: Option<messaging::FirstToolFeedback>,
    #[serde(skip)]
    pub approval_context: Option<messaging::ToolApprovalContext>,
}

fn session_workspace(cwd: Option<&Path>, dir: &Path) -> bool {
    cwd.and_then(|path| path.strip_prefix(dir).ok()) == Some(Path::new("workspace"))
}

impl Receipt {
    pub(super) fn is_inbound_submission(&self) -> bool {
        matches!(self.input_id.as_deref().and_then(|id| id.split_once(':')),
            Some(("inbound" | "inbound-response" | "inbound-background", _)))
    }

    // Earlier Chat Completions used an unattended, unpinned delegated
    // producer in an adapter-owned session. Only its keyed requests qualify.
    fn legacy_inbound_chat(&self) -> bool {
        self.internal_background && self.unattended && self.model_route_pinned == Some(false)
            && self.submitter.is_none() && self.group.is_none() && self.channel.is_none()
            && self.input_id.as_deref().is_some_and(|id| id.starts_with("inbound:idem:"))
    }

    /// The identity an effect of this turn is performed under.
    pub(super) fn effect_identity(&self, profile: &str, sid: &str) -> EffectIdentity {
        EffectIdentity {
            profile: profile.to_owned(),
            session: sid.to_owned(),
            workspace: self.workspace.clone(),
            actor: self.actor.clone().unwrap_or_else(|| EffectActor::producer("recovered")),
            execution_generation: self.generation,
            route_generation: Some(self.route_generation),
        }
    }

    pub(super) fn check_controller(&self, peer: &Peer) -> Result<(), RpcError> {
        self.check_actor(&peer.effect_actor())
    }

    pub(super) fn check_actor(&self, controller: &EffectActor) -> Result<(), RpcError> {
        let allowed = match &self.actor {
            Some(actor) => actor.admit_controller(controller).is_ok(),
            None => matches!(controller, EffectActor::Operator { .. }),
        };
        if !allowed {
            return Err(RpcError::new(4403, "permission_denied", "This client cannot control that admission"));
        }
        Ok(())
    }

    pub(super) fn matches_workspace(&self, settings: &Settings) -> bool {
        // Pre-binding receipts inherit the current workspace in run_turn.
        self.workspace.as_deref().is_none_or(|bound| settings.cwd.as_deref() == Some(Path::new(bound)))
    }

    pub(super) fn group_round_outcome(&self, running: bool) -> GroupRoundOutcome<'_> {
        let status = match self.status.as_str() {
            "queued" => "pending",
            "started" if running => "pending",
            "started" => "unknown",
            "terminal" => self.outcome.as_deref().unwrap_or("unknown"),
            status => status,
        };
        let error = self.result.as_ref().and_then(|value| {
            value["error"].as_str().or_else(|| value["reason"].as_str())
        });
        GroupRoundOutcome { status, error }
    }

    pub(super) fn bound_route(&self, home: &Path, mut current: Config) -> Result<mercury_engine::inference::ProviderRoute> {
        if let Some(endpoint) = &self.admitted_endpoint {
            current = endpoint.load(home, &current)?;
        } else if self.channel.is_none()
            && (self.options.provider_group.is_some() || current.kind == mercury_engine::ProviderKind::CliProxyApi)
        {
            anyhow::bail!("The older admission has no saved provider binding. Select a provider and submit it again.");
        }
        current.model.clone_from(&self.model);
        Ok(mercury_engine::inference::ProviderRoute::new(current, self.options.provider_group.clone()))
    }

    fn legacy_background_rpc(&self) -> bool {
        // Old RPCs and manual, unpinned cron runs shared the delegated actor.
        // Never recover a producer's key, a member's namespace or a group child.
        !self.internal_background && !self.unattended && self.model_route_pinned == Some(false)
            && self.group.as_ref().is_none_or(|group| group.first)
            && self.input_id.as_deref().is_some_and(|id| {
                !id.starts_with("cron:") && !id.starts_with("webhook:") && !id.starts_with("teams:")
            })
    }

    fn matches_submission(&self, candidate: &Receipt, origin: &AdmissionOrigin<'_>) -> bool {
        // Replaying an id is not supervision: even an operator cannot adopt
        // somebody else's key. Pre-identity receipts are recoverable by the
        // profile owner or by the authenticated producer on its original route.
        let same_actor = match &self.actor {
            Some(EffectActor::Producer { class }) if class == "delegated"
                && matches!(candidate.actor, Some(EffectActor::Operator { account: None }))
                && matches!(origin, AdmissionOrigin::Background { inbound: true, .. })
                => self.legacy_inbound_chat(),
            // Pre-upgrade member RPCs carried a producer actor plus a verified submitter.
            Some(EffectActor::Producer { class }) if class == "delegated"
                && !self.internal_background && self.submitter.is_some()
                && matches!(candidate.actor, Some(EffectActor::Member { .. }))
                => self.submitter == candidate.submitter,
            // Older RPCs without a submitter can be recovered by the local owner.
            Some(EffectActor::Producer { class }) if class == "delegated"
                && matches!(candidate.actor, Some(EffectActor::Operator { account: None }))
                && matches!(origin, AdmissionOrigin::Background { client: Some(peer), .. } if peer.local_native)
                => self.legacy_background_rpc(),
            Some(actor) => candidate.actor.as_ref() == Some(actor),
            None => matches!(candidate.actor, None | Some(EffectActor::Operator { .. } | EffectActor::Producer { .. }))
                || self.peer_admission.is_some() && self.peer_admission == candidate.peer_admission,
        };
        if !same_actor {
            return false;
        }
        let text_matches = match self.original_text_digest {
            Some(original) => ring::digest::digest(&ring::digest::SHA256, candidate.text.as_bytes()).as_ref() == original,
            None => self.text == candidate.text,
        };
        let attachments_match = match self.rewound_attachments_digest {
            Some(original) => serde_json::to_vec(&candidate.attachments).is_ok_and(|bytes| {
                ring::digest::digest(&ring::digest::SHA256, &bytes).as_ref() == original
            }),
            None => self.attachments == candidate.attachments,
        };
        // A replacement and a queued send are different deliveries of the same identity: replaying
        // one as the other would return the stored receipt as if the new delivery had been admitted.
        // `replacement` is the durable marker for that: `priority` is only the scheduling hint and
        // parking clears it, so a resumed replacement still replays under its own identity.
        text_matches && attachments_match && self.unattended == candidate.unattended
            && self.replacement == candidate.replacement
    }

    fn remember_original_text(&mut self) {
        if self.input_id.is_some() && self.original_text_digest.is_none() {
            let digest = ring::digest::digest(&ring::digest::SHA256, self.text.as_bytes());
            self.original_text_digest = Some(digest.as_ref().try_into().expect("SHA-256 digest has 32 bytes"));
        }
    }

    pub(super) fn replace_queued_text(&mut self, text: &str) {
        self.remember_original_text();
        self.text = text.to_owned();
    }

    /// `prompt.steer_queued` transfer: the queued admission leaves the
    /// queue terminally bound to the running claim's generation.
    pub(super) fn mark_steered(&mut self, generation: u64, epoch: u64) {
        self.status = "terminal".into();
        self.outcome = Some("steered".into());
        self.generation = generation;
        self.owner_epoch = Some(epoch);
    }

    pub(super) fn revert_steer(&mut self) {
        self.status = "queued".into();
        self.outcome = None;
        self.generation = 0;
        self.owner_epoch = None;
    }

    pub(super) fn redact_rewound_payload(&mut self) -> Result<()> {
        self.remember_original_text();
        if self.input_id.is_some() {
            let bytes = serde_json::to_vec(&self.attachments)?;
            let digest = ring::digest::digest(&ring::digest::SHA256, &bytes);
            self.rewound_attachments_digest = Some(digest.as_ref().try_into().expect("SHA-256 digest has 32 bytes"));
        }
        self.text.clear();
        self.attachments.clear();
        Ok(())
    }
    pub(super) fn value(&self, profile: &str, sid: &str, authority_epoch: u64, include_result: bool) -> Value {
        let epoch = self.owner_epoch.or((self.generation > 0).then_some(1)).unwrap_or(authority_epoch);
        let mut result = json!({"admission_id":self.id,"ref":{"profile_id":profile,"session_id":sid},
            "sequence":self.sequence,"status":self.status,"outcome":self.outcome,
            "authority_epoch":epoch,"execution_generation":self.generation,"route_generation":self.route_generation});
        if let Some(occurrence) = &self.loop_occurrence { result["loop_occurrence"] = json!(occurrence); }
        if let Some(group) = &self.group { group.attribute(&mut result); }
        if let Some(routing) = &self.routing { prompt_hooks::attach_routing(&mut result, sid, routing); }
        if include_result {
            result["result"] = json!(self.result);
            if let Some(delivery) = self.python_delivery { result["memory_delivery"] = json!(delivery); }
        }
        result
    }
    pub(super) fn peer_value(&self, profile: &str, sid: &str, authority_epoch: u64) -> Value {
        let mut receipt = self.value(profile, sid, authority_epoch, true);
        if let Some(peer) = &self.peer_admission { receipt["peer"] = json!(peer.identity); receipt["request_id"] = json!(peer.request_id); }
        receipt
    }
}
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Authority {
    version: u32,
    pub(super) generation: u64,
    pub(super) receipts: VecDeque<Receipt>,
    #[serde(default)]
    pub(super) route: SessionRoute,
    #[serde(default, skip_serializing_if = "VecDeque::is_empty")]
    pub(super) handoffs: VecDeque<RouteHandoff>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) session_loop: Option<LoopState>,
    #[serde(default, skip_serializing_if = "VecDeque::is_empty")]
    pub(super) loop_mutations: VecDeque<LoopMutation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) source_rewinds: Vec<memory_capture::CommittedRewind>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) source_moves: Vec<memory_move::MovedSource>,
    #[serde(default)]
    imported_queue: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) staged: BTreeMap<String,Attachment>,
    /// When each turn of a restored chat was sent, by turn index. A restore keeps no receipts, which
    /// belong to the gateway that admitted the work.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) restored_times: BTreeMap<usize, i64>,
}

impl Default for Authority {
    fn default() -> Self {
        Self {
            version: 1,
            generation: 0,
            receipts: VecDeque::new(),
            route: SessionRoute::default(),
            handoffs: VecDeque::new(),
            session_loop: None,
            loop_mutations: VecDeque::new(),
            source_rewinds: Vec::new(),
            source_moves: Vec::new(),
            imported_queue: false,
            staged: BTreeMap::new(),
            restored_times: BTreeMap::new(),
        }
    }
}

impl Authority {
    pub(super) fn recover(
        writer: &ConversationWriter,
        dir: &Path,
        settings: &Settings,
        relocated_from: Option<&Path>,
        turns: usize,
        hosted_rooms: bool,
    ) -> Result<Self> {
        let mut authority: Self = writer
            .authority()
            .map(serde_json::from_value)
            .transpose()?
            .unwrap_or_default();
        ensure!(
            authority.version == 1,
            "Unsupported gateway admission record"
        );
        let mut changed = authority.restore_queue_bindings(dir, relocated_from);
        authority.generation = authority
            .generation
            .max(settings.execution_generation)
            .max(turns as u64);
        for receipt in &mut authority.receipts {
            if receipt.admitted_endpoint.is_none()
                && receipt.status != "terminal"
                && receipt.channel.is_none()
                && let Some(endpoint) = &settings.model_endpoint
            {
                receipt.admitted_endpoint = Some(endpoint.clone());
                changed = true;
            }
            // Older migration records stored an unverified desktop index in the committed slot.
            if receipt.admitted_ns == 0 && receipt.turn_index.is_some()
                && receipt.input_id.as_deref().is_some_and(|id| id.starts_with("legacy-queue-v1-"))
                && (receipt.status == "unknown" || receipt.result.as_ref().is_some_and(|v| v["unknown_execution"] == true))
            {
                receipt.legacy_turn_hint = receipt.turn_index.take();
                changed = true;
            }
            if receipt.status == "started" {
                receipt.status = "unknown".into();
                changed = true;
            }
        }
        changed |= authority.cancel_unavailable_hosted_queue(hosted_rooms);
        if let Some(state) = authority.session_loop.as_mut()
            && let Some(occurrence) = state.active.clone()
            && authority.receipts.iter().any(|receipt| {
                receipt.status == "unknown" && receipt.loop_occurrence.as_ref() == Some(&occurrence)
            })
        {
            state.settle(&occurrence, "unknown", "", None, chrono::Utc::now().timestamp_millis());
            changed = true;
        }
        if !authority.imported_queue && authority.allows_background() {
            match fs::read(dir.join("queued-prompts.json")) {
                Ok(bytes) => {
                    authority.import_legacy(serde_json::from_slice(&bytes)?, settings, dir)?;
                    authority.imported_queue = true;
                    changed = true;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        if changed {
            authority.persist(writer, None)?;
        }
        Ok(authority)
    }

    fn import_legacy(&mut self, queue: LegacyQueue, settings: &Settings, dir: &Path) -> Result<()> {
        let pending = queue
            .in_flight
            .into_iter()
            .map(|claim| (claim.entry, Some(claim.turn_index)))
            .chain(queue.entries.into_iter().map(|entry| (entry, None)));
        for (entry, turn_index) in pending {
            Attachment::validate_set(&entry.attachments)?;
            self.receipts.push_back(Receipt {
                loop_occurrence: None,
                id: new_id(),
                input_id: Some(format!("legacy-queue-v1-{}", entry.id)),
                priority: false,
                replacement: false,
                sequence: self.receipts.len() as u64 + 1,
                text: entry.text,
                original_text_digest: None,
                attachments: entry.attachments,
                rewound_attachments_digest: None,
                options: settings.generation_options.clone(),
                model: settings.model.clone().unwrap_or_default(),
                admitted_endpoint: settings.model_endpoint.clone(),
                generation: if turn_index.is_some() {
                    self.generation
                } else {
                    0
                },
                route_generation: self.route.generation,
                peer_admission: None,
                client_turn: None,
                owner_epoch: turn_index.is_some().then_some(1),
                status: if turn_index.is_some() {
                    "unknown"
                } else {
                    "parked"
                }
                .into(),
                outcome: None,
                result: None,
                turn_index: None,
                legacy_turn_hint: turn_index,
                admitted_ns: 0,
                committed_ns: None,
                python_selection: None,
                python_delivery: None,
                unattended: false,
                internal_background: false,
                model_route_pinned: None,
                channel: None,
                ordinary_chat: false,
                member_turn: None,
                verified_login: None,
                governed_memory: None,
                capture: None,
                memory_retention: None,
                group: None,
                submitter: None,
                actor: Some(EffectActor::producer("legacy-queue")),
                workspace: settings.cwd.as_ref().map(|cwd| cwd.to_string_lossy().into_owned()),
                session_workspace: session_workspace(settings.cwd.as_deref(), dir),
                routing: None,
            });
        }
        Ok(())
    }

    pub(super) fn pending(&self, profile: &str, sid: &str, authority_epoch: u64) -> Value {
        json!(
            self.receipts
                .iter()
                .filter(|item| item.status != "terminal")
                .map(|item| {
                    let mut row = item.value(profile, sid, authority_epoch, false);
                    row["text"] = json!(item.text);
                    row["turn_index"] = json!(item.turn_index);
                    if let Some(hint) = item.legacy_turn_hint { row["legacy_turn_index"] = json!(hint); }
                    row["model"] = json!(item.model);
                    row["attachments"] = json!(item.attachments);
                    row["submission_id"] = json!(item.input_id);
                    row
                })
                .collect::<Vec<_>>()
        )
    }

    pub(super) fn implicit_group_round(&self, active: Option<&str>) -> Option<&str> {
        let receipt = match active {
            Some(id) => self.receipts.iter().find(|receipt| receipt.id == id),
            // A parked or unknown head blocks the queue; do not skip it.
            None => self.next_receipt()
                .filter(|receipt| receipt.status == "queued"),
        }?;
        receipt.group.as_ref().map(|group| group.round.as_str())
    }

    /// Both the round outcome and the reconnect roster cover the contiguous
    /// admissions starting at the root. A child ID never selects a partial round.
    pub(super) fn round_receipts<'a>(&'a self, round: &'a str) -> impl Iterator<Item = &'a Receipt> {
        self.receipts.iter()
            .skip_while(move |receipt| receipt.id != round)
            .take_while(move |receipt| receipt.group.as_ref()
                .is_some_and(|group| group.round == round))
    }

    pub(super) fn group_round<'a>(&'a self, round: &'a str, running: bool) -> Option<GroupRoundOutcome<'a>> {
        let mut members = self.round_receipts(round).peekable();
        members.peek()?;
        // Use the first unfinished or unsuccessful member, not the last receipt:
        // a failure can cancel several later members in the same commit.
        Some(members
            .find(|member| member.outcome.as_deref() != Some("complete"))
            .map_or(GroupRoundOutcome { status: "complete", error: None }, |member| {
                member.group_round_outcome(running)
            }))
    }

    pub(super) fn persist(
        &self,
        writer: &ConversationWriter,
        history: Option<&History>,
    ) -> Result<()> {
        writer.commit(history, &serde_json::to_value(self)?)
    }

    pub(super) fn persist_checked(
        &self,
        writer: &ConversationWriter,
        history: &History,
        check: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        writer.commit_checked(Some(history), &serde_json::to_value(self)?, check)
    }

    pub(super) fn cancel_queued_loop_occurrences(&mut self, loop_id: &str) -> bool {
        let mut cancelled = false;
        for receipt in &mut self.receipts {
            if matches!(receipt.status.as_str(), "queued" | "parked")
                && receipt.loop_occurrence.as_ref().is_some_and(|tick| tick.loop_id == loop_id)
            {
                receipt.status = "terminal".into();
                receipt.outcome = Some("cancelled".into());
                receipt.result = Some(json!({"status":"cancelled","reason":"Loop was paused, stopped, or replaced"}));
                cancelled = true;
            }
        }
        cancelled
    }

    /// Rewrites the prompt of a goal wakeup that has not started, so it carries
    /// the criteria as they are now rather than when it was queued.
    pub(super) fn refresh_queued_loop_prompts(&mut self) {
        let Some(state) = &self.session_loop else { return };
        for receipt in &mut self.receipts {
            if let Some(occurrence) = receipt.loop_occurrence.as_ref()
                && occurrence.loop_id == state.id
                && matches!(receipt.status.as_str(), "queued" | "parked")
            {
                receipt.text = state.wake_prompt(occurrence);
            }
        }
    }

    /// A replacement admitted while a parked row waited claimed a slot that row holds. Once the
    /// row returns to the queue it keeps its place ahead of the replacement, so the replacement
    /// loses that claim; it still carries `replacement`, so it never joins a batch either way.
    fn release_parked_claims(next: &mut Authority, resumed: usize) {
        for later in next.receipts.iter_mut().skip(resumed + 1) {
            later.priority = false;
        }
    }

    pub(super) fn park_queued(&mut self) {
        for receipt in self.receipts.iter_mut().filter(|receipt| receipt.status == "queued") {
            receipt.status = "parked".into();
            // Parking suspends the queue the replacement claimed its slot against, so the claim
            // does not survive the resume: the resumed queue runs in admission order again.
            receipt.priority = false;
        }
    }

    pub(super) fn cancel_group(&mut self, round: &str) {
        for receipt in &mut self.receipts {
            if receipt.status == "queued" && receipt.group.as_ref().is_some_and(|group| group.round == round) {
                receipt.status = "terminal".into();
                receipt.outcome = Some("cancelled".into());
                receipt.result = Some(json!({"status":"cancelled","reason":"A prior group member did not complete"}));
            }
        }
    }

    pub(super) fn allows_background(&self) -> bool {
        self.route.is_native() && is_initial_route_generation(&self.route.generation)
    }

    pub(super) fn cancel_unavailable_hosted_queue(&mut self, hosted_rooms: bool) -> bool {
        let Err(error) = self.route.check_hosted_execution(hosted_rooms) else {
            return false;
        };
        let mut changed = false;
        for receipt in &mut self.receipts {
            if matches!(receipt.status.as_str(), "queued" | "parked") {
                receipt.status = "terminal".into();
                receipt.outcome = Some("cancelled".into());
                receipt.result = Some(json!({"status":"cancelled","reason":error.data["reason"]}));
                changed = true;
            }
        }
        changed
    }

    pub(super) fn peer_receipt(&self, admission: &PeerAdmission) -> Option<&Receipt> {
        self.receipts.iter().find(|receipt| {
            receipt.peer_admission.as_ref() == Some(admission)
                && receipt.group.as_ref().is_none_or(|member| member.first)
        })
    }

    // Admission and a deferred FIFO claim can straddle a new delegation.
    fn loop_ready(&self, session: &LiveSession) -> bool {
        self.session_loop.as_ref().is_some_and(|state| !state.waiting_for_child(session))
    }

    /// Start the FIFO head and the compatible queued prefix behind it as one execution,
    /// at one generation, in one durable write. `allow_loop` is answered once, for a
    /// scheduled head only; a loop wake is never batched with anything else.
    /// A stale workspace returns the blocked index without consuming a generation.
    fn claim(&mut self, turns: usize, authority_epoch: u64, hosted_rooms: bool,
        settings: &Settings, drain: bool, allow_loop: impl FnOnce() -> bool,
        admits: &dyn Fn(&Receipt) -> bool) -> Result<Option<Claim>, usize> {
        if self.route.check_hosted_execution(hosted_rooms).is_err() {
            return Ok(None);
        }
        let allows_scheduled_work = self.allows_background();
        let Some(head_index) = self.next_execution() else {
            return Ok(None);
        };
        let head = &self.receipts[head_index];
        if head.status != "queued" || !self.route.matches_receipt(head)
            || (head.loop_occurrence.is_some() && (!allows_scheduled_work || !allow_loop()))
        {
            return Ok(None);
        }
        if !head.matches_workspace(settings) {
            return Err(head_index);
        }
        // A submitter's permission is rechecked at claim time, not only at admission.
        if !admits(head) {
            return Ok(None);
        }
        // An interrupting admission is a whole execution of its own: the turn it replaced
        // stopped for it, and the waiting batch drains unchanged afterwards.
        let plan = if drain && !head.priority && !head.replacement {
            self.drain_plan(head_index, admits)
        } else {
            vec![head_index]
        };
        Ok(Some(self.start_execution(&plan, turns, authority_epoch)))
    }

    pub(super) fn next_receipt(&self) -> Option<&Receipt> {
        self.receipts.get(self.next_execution()?)
    }

    /// The admission the next execution starts. An interrupting send takes the slot ahead
    /// of older queued work; every other case leaves the first unfinished admission where
    /// it is, so a parked or unknown head still blocks the queue instead of being skipped.
    ///
    /// A replacement that a lost worker left unresolved keeps that slot even when it was
    /// stored behind older rows, because the waiting batch must not run in the place it
    /// took before a client resolves it. Parking is a deliberate suspension and keeps the
    /// old behaviour: `park_queued` parks the queue with it.
    fn next_execution(&self) -> Option<usize> {
        if let Some(unresolved) = self
            .receipts
            .iter()
            .position(|item| item.priority && item.status == "unknown")
        {
            return Some(unresolved);
        }
        let first = self.receipts.iter().position(|item| item.status != "terminal")?;
        if self.receipts[first].status != "queued" {
            return Some(first);
        }
        self.receipts
            .iter()
            .position(|item| item.priority && item.status == "queued")
            .or(Some(first))
    }
}

pub(super) fn stale_workspace(view: &View) -> RpcError {
    RpcError::fenced(Refusal::StaleWorkspace.reason(), Refusal::StaleWorkspace.message(), view)
}

#[derive(Deserialize)]
struct LegacyQueue {
    entries: Vec<LegacyEntry>,
    in_flight: Option<LegacyClaim>,
}
#[derive(Deserialize)]
struct LegacyClaim {
    entry: LegacyEntry,
    turn_index: usize,
}
#[derive(Deserialize)]
struct LegacyEntry {
    id: u64,
    text: String,
    #[serde(default)]
    attachments: Vec<Attachment>,
}

enum AdmissionOrigin<'a> {
    Loop(LoopOccurrence),
    Chat {
        login: Option<auth::mercury::VerifiedLogin>, expected_route_generation: Option<u64>,
        actor: EffectActor, local_native: bool, client_turn: Option<ClientTurn>,
    },
    Member {
        actor: teams::MemberTurn,
        login: auth::mercury::VerifiedLogin,
        expected_route_generation: Option<u64>,
    },
    Background {
        inbound: bool,
        unattended: bool,
        scheduled_route: Option<&'a provider_catalog::Selection>,
        submitter: Option<Submitter>,
        client: Option<&'a Peer>,
    },
    Channel,
    Telegram,
    Peer { admission: PeerAdmission, grant: PeerRouteGrant },
}

impl AdmissionOrigin<'_> {
    fn client_turn(&self) -> Option<ClientTurn> {
        match self {
            Self::Chat { client_turn, .. } => client_turn.clone(),
            _ => None,
        }
    }

    /// A local-native desktop client captures draft blobs itself and
    /// submits full objects without gateway staging, so the staged
    /// digest fence does not apply to its Chat admissions; admission
    /// still integrity-checks those blobs (`validate_snapshot`), and
    /// the generation>1 exact-match fence below still applies. Every
    /// other Chat admission (remote canonical, HTTP login) and every
    /// Member admission remains fenced.
    fn local_native(&self) -> bool {
        matches!(self, Self::Chat { local_native: true, .. })
    }

    /// The actor this admission belongs to. A producer class is never an operator:
    /// only an operator may settle its approvals or publish on its behalf.
    fn actor(&self) -> EffectActor {
        match self {
            Self::Chat { actor, .. } => actor.clone(),
            Self::Member { actor, .. } => EffectActor::Member { account: EffectActor::account(actor.account()) },
            Self::Peer { admission, .. } => EffectActor::Peer { actor: admission.identity.actor.clone() },
            Self::Loop(_) => EffectActor::producer("scheduled"),
            Self::Background { client, .. } => client.map(Peer::effect_actor).unwrap_or_else(|| EffectActor::producer("delegated")),
            Self::Channel => EffectActor::producer("channel"),
            Self::Telegram => EffectActor::producer("telegram"),
        }
    }

    fn check_route(&self, view: &View, hosted_rooms: bool) -> Result<(), RpcError> {
        let authority = &view.authority;
        let allowed = match self {
            Self::Chat { expected_route_generation, .. }
            | Self::Member { expected_route_generation, .. } => {
                authority.route.is_native()
                    && expected_route_generation.unwrap_or_else(initial_route_generation)
                        == authority.route.generation
            }
            Self::Peer { grant, .. } => {
                return authority.route.check_peer(grant, hosted_rooms).map_err(|error| {
                    if !grant.hosted_room && error.data["reason"] == "stale_route" {
                        stale_route(view)
                    } else {
                        error
                    }
                });
            }
            Self::Background { client: Some(peer), .. } => {
                peer.check_native_route(view)?;
                authority.allows_background()
            }
            Self::Loop(_) | Self::Background { .. } | Self::Channel | Self::Telegram => authority.allows_background(),
        };
        if allowed { Ok(()) } else { Err(stale_route(view)) }
    }
}

pub(super) fn require_attachment_route(view: &View, expected: u64) -> Result<(), RpcError> {
    if !view.authority.route.is_native() || view.authority.route.generation != expected {
        return Err(stale_route(view));
    }
    Ok(())
}

pub(super) fn stale_route(view: &View) -> RpcError {
    let mut error = RpcError::fenced("stale_route", "The session route changed; refresh before submitting work", view);
    error.data["route_generation"] = json!(view.authority.route.generation);
    error
}

struct SubmissionFence {
    instance: String,
    revision: u64,
    generation: u64,
}

// Hold both locks through publication, releasing the members before the group.
#[derive(Default)]
struct RosterGuards {
    _bots: Vec<OwnedRwLockReadGuard<()>>,
    _group: Option<OwnedRwLockReadGuard<()>>,
}

/// The staged-set refusal for one candidate, shared by `file.attach` and
/// the `image.*` verbs: re-staging the identical snapshot is a no-op, a
/// new snapshot must fit the part count and the combined size. Callers
/// check the previewed (not yet captured) attachment so a refusal writes
/// no blob. Sums saturate: persisted entries are client-shaped data.
pub(super) fn staged_cap_error(
    staged: &BTreeMap<String, Attachment>,
    key: &str,
    attachment: &Attachment,
) -> Option<RpcError> {
    // Duplicate detection is keyed by the digest path (the staged-map
    // key, which is the snapshot path for this digest), not by full
    // snapshot equality: re-staging the same bytes under a different
    // name replaces that entry in place, adds no part and no bytes,
    // so it passes before the cap checks even at a cap.
    if staged.contains_key(key)
        || staged
            .values()
            .any(|entry| entry.content_digest() == attachment.content_digest())
    {
        return None;
    }
    if staged.len() >= mercury_engine::MAX_ATTACHMENTS {
        return Some(RpcError::invalid(format!(
            "too many staged attachments (cap is {}); detach one first",
            mercury_engine::MAX_ATTACHMENTS
        )));
    }
    let staged_bytes = staged
        .values()
        .fold(0usize, |total, entry| total.saturating_add(entry.byte_len()));
    if staged_bytes.saturating_add(attachment.byte_len()) > mercury_engine::MAX_ATTACHMENT_TOTAL_BYTES {
        return Some(RpcError::invalid(format!(
            "staged attachments exceed the {} MiB combined limit; detach one first",
            mercury_engine::MAX_ATTACHMENT_TOTAL_BYTES / (1024 * 1024)
        )));
    }
    None
}

impl Shared {
    pub(super) async fn submit_http(
        self: &Arc<Self>,
        params: &Value,
        login: Option<auth::mercury::VerifiedLogin>,
    ) -> RpcResult {
        required_string(params, "submission_id")?;
        reject_options(params, &["client_mcp"])?;
        Box::pin(self.submit_chat(params, None, login, None)).await
    }

    pub(super) async fn submit_chat(
        self: &Arc<Self>,
        params: &Value,
        peer: Option<&Peer>,
        login: Option<auth::mercury::VerifiedLogin>,
        client_turn: Option<ClientTurn>,
    ) -> RpcResult {
        reject_options(
            params,
            &[
                "api_text",
                "model_override",
                "turn_author",
                "voice_context",
                "voice_turn",
                "truncate_before_row_id",
                "truncate_before_user_ordinal",
                "truncate_before_message_id",
                "confirm_truncate",
                "display_kind",
            ],
        )?;
        let text = required_string(params, "text")?.trim().to_owned();
        let expected_route_generation = params.get("expected_route_generation").map(|value| {
            value.as_u64().filter(|generation| *generation > 0)
                .ok_or_else(|| RpcError::invalid("expected_route_generation must be a positive integer"))
        }).transpose()?;
        let session = match peer {
            Some(peer) => self.attached(params, peer).await?,
            None => self.resolve(params).await?,
        };
        // The dispatch peer's local-native grant (a private local
        // control-socket ticket) marks the trusted desktop client,
        // whose draft blobs are captured client-side and submitted as
        // full objects with no gateway staging. Members never qualify,
        // and the HTTP-login path (no peer) never qualifies either.
        let local_native = peer.is_some_and(|peer| peer.local_native && peer.member.is_none());
        let mut attachments = Vec::new();
        {
            let view = lock(&session.view);
            if let Some(raw) = params.get("attachments").filter(|v| !v.is_null()) {
                for item in raw.as_array().ok_or_else(||RpcError::invalid("attachments must be an array"))? {
                    let attachment = if let Some(path) = item["path"].as_str() {
                        let staged = view.authority.staged.get(path).ok_or_else(||RpcError::invalid("File was not staged in this session"))?;
                        if item["mime"].as_str().is_some_and(|mime| mime!=staged.media_type) { return Err(RpcError::invalid("Mismatched attachment type")); }
                        staged.clone()
                    } else {
                        let attachment: Attachment = serde_json::from_value(item.clone()).map_err(|e| RpcError::invalid(e.to_string()))?;
                        // A forged full object must not resurrect a detached
                        // attachment of any type (its blob lingers until
                        // overwritten): for every peer except a local-native
                        // one, items without `path` must match a currently
                        // staged snapshot by digest and size. The local
                        // desktop client instead captures draft blobs
                        // itself (no gateway staging; restaging exists only
                        // on its remote branch) and submits them as full
                        // objects, so that flow passes here and admission
                        // integrity-checks the blobs instead. Members,
                        // remote canonical peers, and HTTP-login submits
                        // remain fenced here, and the route-generation>1
                        // admission below still requires an exact staged
                        // match for everyone.
                        if !local_native && !view.authority.staged.values().any(|staged| staged.content_digest() == attachment.content_digest() && staged.byte_len() == attachment.byte_len())
                        {
                            return Err(RpcError::invalid("File was not staged in this session"));
                        }
                        attachment
                    };
                    attachments.push(attachment);
                }
            }
            // Stock composers send ordinary files as standalone @file lines
            // and also send explicit {path,mime} references for images.
            for path in text.lines().filter_map(|line| line.trim().strip_prefix("@file:")) {
                if let Some(staged) = view.authority.staged.get(path) && !attachments.contains(staged) { attachments.push(staged.clone()); }
            }
        }
        let member = peer.and_then(|peer| peer.member);
        if let Some(actor) = member && !attachments.is_empty() {
            let summary = lock(&session.summary).clone();
            self.authorize_member_session(&actor, &summary, &["use_session", "attach_files"])?;
            let view = lock(&session.view);
            if attachments.iter().any(|attachment| !view.authority.staged.values().any(|staged| staged == attachment)) {
                return Err(RpcError::invalid("A member attachment must be staged in this conversation"));
            }
        }
        Attachment::validate_set(&attachments).map_err(|e| RpcError::invalid(e.to_string()))?;
        if (text.is_empty() && attachments.is_empty()) || text.len() > MAX_PROMPT_BYTES {
            return Err(RpcError::invalid(
                "Enter a message or a staged attachment within the prompt limit",
            ));
        }
        let input = optional_string(params, "submission_id")?
            .or(optional_string(params, "input_id")?)
            .map(str::to_owned);
        if matches!(&input,Some(s) if s.is_empty() || s.len()>256) {
            return Err(RpcError::invalid(
                "submission identity must contain 1-256 bytes",
            ));
        }
        let queue = params["queued"].as_bool().unwrap_or(false);
        // An interrupting send names the running admission it replaces: it is admitted beside
        // that turn and is never one more member of the waiting batch.
        let canonical = peer.is_none_or(|peer| peer.canonical);
        let interrupt = super::turn_control::Interrupting::parse(params, queue, canonical)?;
        if queue && !canonical {
            return Err(RpcError::unsupported(
                "Queueing requires the native gateway protocol",
            ));
        }
        if let Some(peer) = peer && !peer.canonical {
            let sid = required_string(params, "session_id")?;
            let sessions = self.sessions.lock().await;
            if !sessions.get(sid).is_some_and(|live| Arc::ptr_eq(live, &session)) {
                return Err(RpcError::new(4004, "not_found", "The live session was removed"));
            }
            peer.subscribe(&session, sid);
        }
        let fence = if let Some(instance) = params.get("expected_instance_id") {
            Some(SubmissionFence {
                instance: instance.as_str().filter(|s| !s.is_empty()).ok_or_else(|| RpcError::invalid("Invalid expected_instance_id"))?.into(),
                revision: params["expected_revision"].as_u64().ok_or_else(|| RpcError::invalid("expected_revision is required"))?,
                generation: params["expected_generation"].as_u64().ok_or_else(|| RpcError::invalid("expected_generation is required"))?,
            })
        } else { None };
        let expected_route_generation = peer.and_then(Peer::native_route_generation).or(expected_route_generation);
        let input = member.zip(input.as_deref()).map_or(input.clone(), |(actor, id)| {
            Some(format!("teams:{}:{id}", actor.member()))
        });
        let pre = Box::pin(self.run_pre_prompt_submit(
                session, peer, &text, &mut attachments, input.as_deref(),
                queue, interrupt.priority(), local_native, fence, params,
            ))
            .await?;
        let session = pre.session;
        let origin = if let Some(actor) = member {
            let login = login.ok_or_else(teams::denied)?;
            let summary = lock(&session.summary).clone();
            let actor = self.member_turn_at_admission(&actor, login.identity().clone(), &summary, !attachments.is_empty())?;
            AdmissionOrigin::Member { actor, login, expected_route_generation }
        } else {
            let actor = peer.map(Peer::effect_actor).unwrap_or_else(|| EffectActor::operator(
                login.as_ref().map(|login| EffectActor::account(login.identity())),
            ));
            AdmissionOrigin::Chat { login, expected_route_generation, actor, local_native, client_turn }
        };
        // Check the stop after capturing the member revision that publication fences.
        interrupt.authorize(self, peer, params)?;
        let receipt = self
            .admit(session, text, attachments, input, queue, &interrupt, origin, pre.fence, pre.routing)
            .await?;
        self.record_routed_submission(pre.pending).await;
        recovery::finish_submit_reply(canonical, receipt)
    }

    pub(super) async fn submit_peer(self: &Arc<Self>, params: &Value, grant: &PeerRouteGrant) -> RpcResult {
        let session_id = required_string(params, "session_id")?;
        let identity: PeerIdentity = serde_json::from_value(params["peer"].clone())
            .map_err(|_| RpcError::invalid("peer must identify the agent, tenant, actor, and context"))?;
        if session_id != grant.session_id.as_str() || identity != grant.identity {
            return Err(RpcError::new(4403, "permission_denied", "Peer request is outside the route grant"));
        }
        let route_generation = params["route_generation"].as_u64().filter(|generation| *generation > 0)
            .ok_or_else(|| RpcError::invalid("route_generation must be a positive integer"))?;
        if route_generation != grant.generation {
            return Err(RpcError::new(4001, "stale_route", "The request generation must match the route grant"));
        }
        let request_id = required_string(params, "request_id")?;
        if request_id.trim().is_empty() || request_id.len() > 256 || request_id.chars().any(char::is_control) {
            return Err(RpcError::invalid("request_id must contain 1-256 bytes without control characters"));
        }
        let text = required_string(params, "text")?;
        if text.trim().is_empty() || text.len() > MAX_PROMPT_BYTES {
            return Err(RpcError::invalid("Enter a message within the prompt limit"));
        }
        let session = self.session(session_id).await?;
        let origin = AdmissionOrigin::Peer {
            admission: PeerAdmission { identity: grant.identity.clone(), request_id: request_id.into() },
            grant: grant.clone(),
        };
        self.admit(session, text.into(), Vec::new(), None, true, &Default::default(), origin, None, None).await
    }

    pub(super) async fn submit_loop(
        self: &Arc<Self>, session: Arc<LiveSession>, occurrence: LoopOccurrence,
    ) -> RpcResult {
        self.admit(session, String::new(), Vec::new(), None, true, &Default::default(), AdmissionOrigin::Loop(occurrence), None, None).await
    }

    pub(super) async fn submit_channel(
        self: &Arc<Self>, session: Arc<LiveSession>, text: String, attachments: Vec<Attachment>, id: String,
    ) -> RpcResult {
        Attachment::validate_set(&attachments).map_err(|error| RpcError::invalid(error.to_string()))?;
        if (text.trim().is_empty() && attachments.is_empty()) || text.len() > MAX_PROMPT_BYTES {
            return Err(RpcError::invalid("Invalid channel input"));
        }
        self.admit(session, text, attachments, Some(id), true, &Default::default(), AdmissionOrigin::Channel, None, None).await
    }

    pub(super) fn start_channel_turn(
        self: &Arc<Self>, session: Arc<LiveSession>, id: &str, permissions: ChannelExecution,
    ) -> Result<()> {
        let _admissions = lock(&self.admissions);
        if let Some(first) = self.claim_channel(&session, id, permissions)? {
            self.register_worker(session, first);
        }
        Ok(())
    }

    pub(super) fn claim_channel(&self, session: &LiveSession, id: &str, permissions: ChannelExecution) -> Result<Option<Claim>> {
        ensure!(lock(&session.settings).channel_route.is_some(), "Expected a channel session");
        self.claim_pending_locked(session, Some((id, permissions)), QueueClaimSource::Connector)
    }

    /// Settle a withdrawn channel input without claiming a turn. A running
    /// receipt must settle through its own worker.
    pub(super) fn retire_channel_submission(&self, session: &LiveSession, id: &str, reason: &str) -> Result<bool> {
        ensure!(lock(&session.settings).channel_route.is_some(), "Expected a channel session");
        let mut view = lock(&session.view);
        let mut next = view.authority.clone();
        let Some(receipt) = next.receipts.iter_mut().find(|receipt| receipt.input_id.as_deref() == Some(id)) else {
            return Ok(true);
        };
        match receipt.status.as_str() {
            "queued" => {
                receipt.status = "terminal".into();
                receipt.outcome = Some("cancelled".into());
                receipt.result = Some(json!({"status":"cancelled","reason":reason}));
            }
            "terminal" => return Ok(true),
            _ => return Ok(false),
        }
        next.persist(&session.writer, None)?;
        view.authority = next;
        view.revision += 1;
        Ok(true)
    }

    pub(super) async fn submit_telegram(self: &Arc<Self>, session: Arc<LiveSession>, text: String, submission_id: String) -> RpcResult {
        if text.trim().is_empty() || text.len() > MAX_PROMPT_BYTES {
            return Err(RpcError::invalid("Invalid Telegram submission"));
        }
        self.admit(session, text, Vec::new(), Some(submission_id), true, &Default::default(), AdmissionOrigin::Telegram, None, None).await
    }

    pub(super) fn start_telegram_turn(self: &Arc<Self>, session: Arc<LiveSession>) -> Result<()> {
        let _admissions = lock(&self.admissions);
        if let Some(first) = self.claim_telegram_turn(&session)? {
            self.register_worker(session, first);
        }
        Ok(())
    }

    pub(super) fn claim_telegram_turn(&self, session: &LiveSession) -> Result<Option<Claim>> {
        ensure!(lock(&session.settings).is_telegram_session(), "Expected a Telegram conversation");
        self.claim_pending_locked(session, None, QueueClaimSource::Connector)
    }

    pub(crate) fn submission_receipt(&self, session: &LiveSession, submission_id: &str) -> Option<Value> {
        let sid = lock(&session.summary).id.clone();
        lock(&session.view).authority.receipts.iter().find(|r|r.input_id.as_deref()==Some(submission_id)).map(|r|r.value(&self.profile_id, &sid, self.authority_epoch, true))
    }

    /// Atomically publish a completed producer turn and its source identity.
    /// Returns false when the conversation is busy. The callback persists the
    /// destination before the result is written. A matching committed result
    /// remains recoverable after handoff without repeating the callback.
    pub(crate) fn try_publish_background_turn(
        &self,
        session: &LiveSession,
        source: &str,
        turn: &mercury_engine::Turn,
        before_publish: impl FnOnce() -> Result<()>,
    ) -> Result<bool> {
        // Read the workspace before taking the view: `info`/`snapshot` hold settings
        // while waiting for view, so a publish must never take them the other way round.
        let workspace = lock(&session.settings).cwd.as_ref().map(|cwd| cwd.to_string_lossy().into_owned());
        let mut view = lock(&session.view);
        let owns_route = view.authority.allows_background();
        let producer = EffectActor::producer(source);
        let source = format!("producer-result:{source}");
        let payload = serde_json::to_value(turn)?;
        if let Some(existing) = view.authority.receipts.iter().find(|r| r.input_id.as_deref() == Some(&source)) {
            ensure!(
                existing.status == "terminal" && existing.outcome.as_deref() == Some("published")
                    && existing.result.as_ref() == Some(&payload),
                "Producer identity reused for another result"
            );
            if owns_route {
                before_publish()?;
            }
            return Ok(true);
        }
        if !owns_route {
            return Err(crate::peer_routes::BackgroundRouteChanged.into());
        }
        if view.running || view.authority.receipts.iter().any(|r| r.status != "terminal") { return Ok(false); }
        let Ok(mut engine) = session.engine.try_lock() else { return Ok(false); };
        before_publish()?;
        let mut history = view.history.clone();
        let turn_index = history.turns.len();
        history.turns.push(turn.clone());
        let mut authority = view.authority.clone();
        authority.generation += 1;
        authority.receipts.push_back(Receipt {
            loop_occurrence: None,
            id: new_id(), input_id: Some(source), text: turn.prompt.clone(), priority: false, replacement: false, original_text_digest: None, attachments: turn.attachments.clone(),
            rewound_attachments_digest: None,
            model: turn.model.clone(), options: GenerationOptions::default(), admitted_endpoint: None, sequence: authority.receipts.len() as u64 + 1,
            generation: authority.generation, owner_epoch: Some(self.authority_epoch), status: "terminal".into(), outcome: Some("published".into()),
            route_generation: authority.route.generation, peer_admission: None, client_turn: None,
            result: Some(payload), turn_index: Some(turn_index), admitted_ns: chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0), unattended: true, model_route_pinned: None, channel: None,
            committed_ns: None, python_selection: None, python_delivery: None, internal_background: false,
            capture: None, memory_retention: None, ordinary_chat: false, legacy_turn_hint: None, group: None, member_turn: None, verified_login: None, governed_memory: None,
            actor: Some(producer),
            workspace,
            submitter: None,
            session_workspace: false,
            routing: None,
        });
        authority.persist(&session.writer, Some(&history))?;
        engine.accept_committed_history(history.clone());
        view.history = history;
        view.generation = authority.generation;
        view.revision += 1;
        view.authority = authority;
        Ok(true)
    }

    async fn lock_admission_roster(
        &self, summary: &SessionSummary, missing_bot: &'static str,
    ) -> Result<RosterGuards, RpcError> {
        let Some(owner) = &summary.bot else { return Ok(RosterGuards::default()); };
        // Lock the group key before looking up its members so edits and
        // deletion cannot race a new admission or a parked one resuming.
        let (group, bots) = if owner.starts_with("group:") {
            let guard = self.bot_read_guard(owner).await;
            let names = self.library.groups().map_err(RpcError::internal)?
                .into_iter().find(|group| group.id == owner.trim_start_matches("group:"))
                .map(|group| group.members).unwrap_or_default();
            (Some(guard), self.bot_read_guards(&names).await)
        } else {
            (None, vec![self.bot_read_guard(owner).await])
        };
        let registered = self.library.session(&summary.id).ok().filter(|current| current.bot == summary.bot)
            .and_then(|current| self.library.active_roster_audience(&current).ok().flatten());
        if registered.is_none() {
            return Err(RpcError::new(4004, "not_found", "The roster chat is no longer active"));
        }
        if group.is_none() && !self.library.bots().map_err(RpcError::internal)?.iter().any(|bot| &bot.name == owner) {
            return Err(RpcError::new(4004, "not_found", missing_bot));
        }
        Ok(RosterGuards { _bots: bots, _group: group })
    }

    #[allow(clippy::too_many_arguments)]
    async fn admit(self: &Arc<Self>, session: Arc<LiveSession>, text:String, attachments:Vec<Attachment>, input:Option<String>, queue: bool, interrupt: &super::turn_control::Interrupting, origin: AdmissionOrigin<'_>, fence: Option<SubmissionFence>, routing: Option<receipt::RouteMetadata>) -> RpcResult {
        let channel = matches!(origin, AdmissionOrigin::Channel);
        let telegram = matches!(origin, AdmissionOrigin::Telegram);
        let (session_is_channel, session_is_telegram) = {
            let settings = lock(&session.settings);
            (settings.channel_route.is_some(), settings.is_telegram_session())
        };
        if channel != session_is_channel {
            return Err(RpcError::invalid("This channel conversation accepts messages through its owning adapter"));
        }
        if telegram != session_is_telegram {
            return Err(RpcError::invalid("Telegram conversations only accept messages from their connector"));
        }
        let summary = lock(&session.summary).clone();
        let _roster = self.lock_admission_roster(&summary, "This bot no longer exists").await?;
        let sid = summary.id.clone();
        let config = lock(&session.config).clone();
        let accepts_profile_memory = lock(&session.settings).accepts_profile_memory();
        let (member_turn, verified_login) = match &origin {
            AdmissionOrigin::Chat { login, .. } => (None, login.clone()),
            AdmissionOrigin::Member { actor, login, .. } => (Some(actor.clone()), Some(login.clone())),
            AdmissionOrigin::Background { client: Some(peer), .. } => {
                let member_turn = peer.member.map(|member| {
                    let login = peer.verified_identity.as_ref().ok_or_else(teams::denied)?;
                    self.member_turn_at_admission(&member, login.identity().clone(), &summary, false)
                }).transpose()?;
                (member_turn, peer.verified_identity.clone())
            }
            _ => (None, None),
        };
        let actor = origin.actor();
        let governed_memory = accepts_profile_memory.then(|| {
            self.prepare_governed_memory(&session, &summary, verified_login.as_ref())
        }).flatten();
        let ordinary_chat = governed_memory.is_some() || matches!(origin, AdmissionOrigin::Chat { .. })
            && accepts_profile_memory && self.prepare_plain_memory(&session, &summary).await;
        let python_selection = if matches!(origin, AdmissionOrigin::Chat { .. })
            && attachments.is_empty()
            && mercury_engine::references::parse(&text).is_empty()
            && !mercury_engine::memory_capture::contains_inline_data(&text)
            && !config.contains_credential(&text)
            && self.python_source_is_active(&summary, &lock(&session.settings))
        {
            self.python_selection_at_admission()
        } else {
            None
        };
        let mut candidate = Receipt {
            id: new_id(),
            input_id: input,
            loop_occurrence: match &origin {
                AdmissionOrigin::Loop(occurrence) => Some(occurrence.clone()),
                _ => None,
            },
            text,
            priority: interrupt.priority(),
            replacement: interrupt.priority(),
            original_text_digest: None,
            attachments,
            rewound_attachments_digest: None,
            options: GenerationOptions::default(),
            model: String::new(),
            admitted_endpoint: None,
            sequence: 0,
            generation: 0,
            route_generation: initial_route_generation(),
            client_turn: origin.client_turn(),
            peer_admission: match &origin {
                AdmissionOrigin::Peer { admission, .. } => Some(admission.clone()),
                _ => None,
            },
            owner_epoch: None,
            status: "queued".into(),
            outcome: None,
            result: None,
            turn_index: None,
            legacy_turn_hint: None,
            admitted_ns: chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0),
            committed_ns: None,
            python_selection,
            python_delivery: None,
            unattended: telegram || matches!(
                origin, AdmissionOrigin::Loop(_) | AdmissionOrigin::Peer { .. } | AdmissionOrigin::Background { unattended: true, .. }
            ),
            internal_background: matches!(origin, AdmissionOrigin::Background { client: None, .. }),
            model_route_pinned: match origin {
                AdmissionOrigin::Background { scheduled_route, .. } => Some(scheduled_route.is_some()),
                _ => None,
            },
            channel: None,
            // Freeze native memory admission at submission. REL access also checks the binding.
            ordinary_chat,
            capture: None,
            memory_retention: None,
            group: None,
            member_turn,
            verified_login,
            governed_memory,
            actor: Some(actor),
            workspace: None,
            submitter: origin.submitter(),
            session_workspace: false,
            routing,
        };
        let started = {
            let _admissions = lock(&self.admissions);
            let settings = lock(&session.settings);
            let mut config = lock(&session.config);
            let mut view = lock(&session.view);
            // A key rotation deferred while a turn ran applies here, before
            // this admission mints its endpoint scope, when no turn is
            // running now. Lock order: settings, config, view, pending.
            if !view.running
                && let Some(rotation) = lock(&session.pending_rotation).take()
            {
                config.api_key.clone_from(&rotation.api_key);
                config.base_url.clone_from(&rotation.config.base_url);
                config.kind = rotation.config.kind;
            }
            origin.check_route(&view, self.hosted_rooms)?;
            candidate.route_generation = view.authority.route.generation;
            if matches!(origin, AdmissionOrigin::Chat { .. } | AdmissionOrigin::Member { .. })
                && !origin.local_native()
                && candidate.attachments.iter().any(|attachment| {
                    !view.authority.staged.values().any(|staged| staged.content_digest() == attachment.content_digest() && staged.byte_len() == attachment.byte_len())
                })
            {
                return Err(RpcError::invalid("File was not staged in this session"));
            }
            if matches!(origin, AdmissionOrigin::Chat { .. } | AdmissionOrigin::Member { .. }) && candidate.route_generation > 1
                && candidate.attachments.iter().any(|attachment| !view.authority.staged.values().any(|staged| staged == attachment))
            {
                return Err(RpcError::invalid("Attach files again for the current session route"));
            }
            // Compare peer request identity across transfers. An earlier route's
            // admission cannot become a new execution or report under a new lease.
            let existing = match &candidate.peer_admission {
                Some(peer) => view.authority.peer_receipt(peer),
                None => candidate.input_id.as_ref().and_then(|input| {
                    view.authority.receipts.iter().find(|receipt| {
                        receipt.peer_admission.is_none() && receipt.input_id.as_ref() == Some(input)
                    })
                }),
            };
            if let Some(existing) = existing {
                if !view.authority.route.matches_receipt(existing) {
                    return Err(stale_route(&view));
                }
                if !existing.matches_submission(&candidate, &origin) {
                    return Err(RpcError::new(
                        4001,
                        "admission_conflict",
                        "Submission identity was reused with a different payload or delivery",
                    ));
                }
                return Ok(self.admission_value(existing, &sid));
            }
            self.require_admission()?;
            interrupt.check_controller(&view, &origin.actor())?;
            if let Some(fence) = &fence {
                if fence.instance != self.instance_id {
                    return Err(RpcError::fenced("owner_changed", "The gateway restarted; reconnect before sending", &view));
                }
                if fence.revision != view.revision || fence.generation != view.generation {
                    return Err(RpcError::fenced("revision_conflict", "Session settings changed; reconnect before sending", &view));
                }
            }
            if let Some(occurrence) = &candidate.loop_occurrence {
                if let Some(existing) = view.authority.receipts.iter()
                    .find(|receipt| receipt.loop_occurrence.as_ref() == Some(occurrence))
                {
                    return Ok(existing.value(&self.profile_id, &sid, self.authority_epoch, false));
                }
                let due = view.authority.session_loop.as_ref().filter(|state| {
                    state.due_for(&session, chrono::Utc::now().timestamp_millis()).as_ref() == Some(occurrence)
                });
                let Some(state) = due.filter(|_| session_loop::eligible(&summary)) else {
                    return Ok(json!({"status":"stale"}));
                };
                candidate.text = state.wake_prompt(occurrence);
            }
            if let AdmissionOrigin::Background { scheduled_route: Some(route), .. } = &origin {
                let expected = route.admission_endpoint().map_err(RpcError::internal)?;
                if settings.model_endpoint.as_ref() != Some(&expected)
                    || config.model != route.config.model
                    || settings.generation_options.provider_group != route.group
                    || provider_catalog::ModelEndpoint::new(expected.id.clone(), &config)
                        .ok().as_ref() != Some(&expected)
                {
                    return Err(RpcError::fenced(
                        "provider_changed", "The scheduled provider changed after preparation", &view,
                    ));
                }
            }
            // Snapshot settings while holding the same locks as session.mutate.
            // A concurrent model change must not slip between fencing and admission.
            candidate.model = config.model.clone();
            candidate.options = settings.generation_options.clone();
            candidate.workspace = settings.cwd.as_ref().map(|cwd| cwd.to_string_lossy().into_owned());
            candidate.session_workspace = session_workspace(settings.cwd.as_deref(), &session.dir);
            let pending = view
                .authority
                .receipts
                .iter()
                .filter(|r| r.status != "terminal")
                .count();
            // An interrupting send is admitted beside the work it replaces; everything else
            // that is not a deliberate queue entry has to wait for the session.
            if interrupt.waits_behind_pending(pending, queue, &view) {
                return Err(RpcError::fenced(
                    "session_busy",
                    "Session has pending work",
                    &view,
                ));
            }
            let members = if let Some(id) = summary.bot.as_deref().and_then(|bot| bot.strip_prefix("group:")) {
                let group = self.library.groups().map_err(RpcError::internal)?.into_iter().find(|group| group.id == id)
                    .ok_or_else(|| RpcError::new(4004, "not_found", "Group no longer exists"))?;
                if group.members.is_empty() { return Err(RpcError::invalid("Group has no members")); }
                let bots = self.library.registered_bots().map_err(RpcError::internal)?;
                GroupMember::capture(&group, &bots, &candidate.id, &summary.title)
                    .ok_or_else(|| RpcError::invalid("Group member no longer exists"))?
            } else { Vec::new() };
            if pending + members.len().max(1) > 51 {
                return Err(RpcError::new(4001, "queue_full", "Session queue is full"));
            }
            config
                .validate()
                .map_err(|e| RpcError::new(4001, "provider_configuration", e.to_string()))?;
            if !channel {
                candidate.admitted_endpoint = Some(match &settings.model_endpoint {
                    Some(binding) => binding.clone(),
                    None => provider_catalog::ModelEndpoint::new(None, &config)
                        .map_err(|error| RpcError::new(4001, "provider_configuration", error.to_string()))?,
                });
            }
            for file in &candidate.attachments {
                file.validate_snapshot(&session.dir)
                    .map_err(|e| RpcError::invalid(e.to_string()))?;
            }
            let mut next = view.authority.clone();
            if let Some(occurrence) = &candidate.loop_occurrence {
                next.session_loop.as_mut().expect("validated due loop").reserve(occurrence);
            }
            candidate.sequence = next.receipts.len() as u64 + 1;
            candidate.group = members.first().cloned();
            next.receipts.push_back(candidate.clone());
            for member in members.into_iter().skip(1) {
                let display = &member.display;
                let mut child = candidate.clone();
                child.id = new_id();
                if child.peer_admission.is_none() {
                    child.input_id = Some(format!("group-child:{}:{}", candidate.id, next.receipts.len()));
                }
                child.text = format!("\u{2063}{display}\u{2063}@{display} — your turn. Reply to the group's last message in your own voice; the earlier replies above are from the other members.");
                child.original_text_digest = None;
                child.rewound_attachments_digest = None;
                child.attachments.clear();
                child.sequence = next.receipts.len() as u64 + 1;
                child.group = Some(member);
                next.receipts.push_back(child);
            }
            // A scheduled loop submission already holds the catalog fence. A
            // regular submit may encounter an older loop at the head of the queue.
            let mut catalog = None;
            let claim = if channel || telegram || !view.can_claim_on_submit(&settings)? {
                None
            } else {
                next.claim(view.history.turns.len(), self.authority_epoch, self.hosted_rooms, &settings, true, || {
                    if !matches!(origin, AdmissionOrigin::Loop(_)) {
                        catalog = self.catalog_edits.try_lock().ok();
                        if catalog.is_none() {
                            return false;
                        }
                    }
                    self.library.session(&sid).is_ok_and(|summary| !summary.archived)
                        && view.authority.loop_ready(&session)
                }, &|receipt| self.submitter_admits(&summary, receipt)).map_err(|_| stale_workspace(&view))?
            };
            if claim.is_none() && next.cancel_unavailable_hosted_queue(self.hosted_rooms) {
                candidate = next.receipts.iter().find(|receipt| receipt.id == candidate.id)
                    .expect("candidate remains after queue settlement").clone();
            }
            self.publish_member_turn(candidate.member_turn.as_ref(), || next.persist(&session.writer, None))
                .map_err(|_| teams::denied())?
                .map_err(RpcError::internal)?;
            view.authority = next;
            view.revision += 1;
            self.skill_curator.note_activity();
            if let Some(claim) = claim {
                // The reply names this submission's own receipt, even when the
                // snapshot started it as a follower of an older head.
                candidate = view.authority.receipts.iter()
                    .find(|receipt| receipt.id == candidate.id)
                    .cloned()
                    .unwrap_or_else(|| claim.head.clone());
                Self::begin(&mut view, &claim.head, self.shutdown.child_token());
                self.register_worker(session.clone(), claim);
                true
            } else {
                false
            }
        };
        if !started {
            self.emit(&session, "session.info", self.info(&session));
        }
        interrupt.committed(&session);
        Ok(self.admission_value(&candidate, &sid))
    }

    pub(super) fn admission_value(&self, receipt: &Receipt, sid: &str) -> Value {
        if receipt.peer_admission.is_some() {
            receipt.peer_value(&self.profile_id, sid, self.authority_epoch)
        } else {
            receipt.value(&self.profile_id, sid, self.authority_epoch, false)
        }
    }

    fn begin(view: &mut View, receipt: &Receipt, cancel: CancellationToken) {
        view.generation = receipt.generation;
        view.running = true;
        view.queued_claim_failure = None;
        view.started = Some(now());
        view.cancel = Some(cancel);
        view.current_admission = Some(receipt.id.clone());
        view.admission_cursor = view.sequence;
        view.turn_approval_mode = None;
        view.corrections = Some(async_channel::bounded(16));
        view.correction_receipts.clear();
    }

    pub(super) fn start_after_loop_control(self: &Arc<Self>, session: Arc<LiveSession>) -> Result<()> {
        self.start_next(session.clone())?;
        self.emit(&session, "session.info", self.info(&session));
        self.scheduler_notify.notify_one();
        Ok(())
    }

    fn claim_next(&self, session: &LiveSession, source: QueueClaimSource<'_>) -> Result<Option<Claim>> {
        let connector_owned = {
            let settings = lock(&session.settings);
            settings.channel_route.is_some() || settings.is_telegram_session()
        };
        if connector_owned {
            return Ok(None);
        }
        self.claim_pending_locked(session, None, source)
    }

    pub(super) fn start_next(self: &Arc<Self>, session: Arc<LiveSession>) -> Result<()> {
        self.start_next_for(session, None)
    }

    pub(super) fn start_next_for(self: &Arc<Self>, session: Arc<LiveSession>, peer: Option<&Peer>) -> Result<()> {
        let _admissions = lock(&self.admissions);
        if let Some(first) = self.claim_next(&session, QueueClaimSource::NativeWake(peer))? {
            self.register_worker(session, first);
        }
        Ok(())
    }

    pub(super) fn settle_unavailable_hosted_queue(&self, session: &LiveSession, view: &mut View) -> Result<()> {
        if view.authority.route.check_hosted_execution(self.hosted_rooms).is_ok() {
            return Ok(());
        }
        let mut next = view.authority.clone();
        if next.cancel_unavailable_hosted_queue(self.hosted_rooms) {
            next.persist(&session.writer, None)?;
            view.authority = next;
            view.revision += 1;
        }
        Ok(())
    }

    fn claim_pending_locked(
        &self, session: &LiveSession, channel: Option<(&str, ChannelExecution)>, source: QueueClaimSource<'_>,
    ) -> Result<Option<Claim>> {
        // Summary preparation and session reads take summary before view. Snapshot
        // it once so neither queue settlement nor the claim reverses that order.
        let summary = lock(&session.summary).clone();
        let sid = &summary.id;
        let settings = lock(&session.settings);
        let mut view = lock(&session.view);
        let report_failure = matches!(source, QueueClaimSource::Worker);
        self.settle_unavailable_hosted_queue(session, &mut view).inspect_err(|error| {
            if report_failure {
                self.emit_locked(session, sid, &mut view, "error",
                    json!({"message":format!("Could not claim queued turn: {error:#}")}));
            }
        })?;
        if let Some(head) = view.failed_queue_head()
            && !matches!(source, QueueClaimSource::NativeWake(Some(peer)) if head.check_controller(peer).is_ok())
        {
            return Ok(None);
        }
        if view.running || !self.is_accepting_work() {
            return Ok(None);
        }
        let admits = |receipt: &Receipt| self.submitter_admits(&summary, receipt);
        Self::settle_unadmitted_queue(&session.writer, &mut view, &admits)?;
        let mut next = view.authority.clone();
        if let Some((key, permissions)) = channel {
            let Some(head) = next.receipts.iter_mut().find(|receipt| receipt.status != "terminal") else {
                return Ok(None);
            };
            if head.status != "queued" || head.input_id.as_deref() != Some(key) {
                return Ok(None);
            }
            if let Some(model) = &permissions.model {
                head.model.clone_from(model);
                head.options.provider_group.clone_from(&permissions.provider_group);
            }
            head.channel = Some(permissions);
        }
        let mut catalog = None;
        let drain = !matches!(source, QueueClaimSource::Connector);
        let attempt = next.claim(view.history.turns.len(), self.authority_epoch, self.hosted_rooms, &settings, drain, || {
            if !view.authority.loop_ready(session) {
                return false;
            }
            // Archive takes the opposite lock order. A busy catalog leaves the
            // loop queued for the scheduler to retry.
            catalog = self.catalog_edits.try_lock().ok();
            catalog.is_some() && self.library.session(sid).is_ok_and(|summary| !summary.archived)
        }, &admits);
        let retain_failure = !matches!(source, QueueClaimSource::Connector) && view.authority.route.is_native();
        let mut failed = |claim: &Receipt, message: std::fmt::Arguments<'_>| {
            if report_failure || retain_failure {
                // The claim is not published, so use its identity from the
                // attempted transaction, not the preceding turn or a later head.
                let mut payload = json!({
                    "reason":"queued_claim_failed","admission_id":claim.id,
                    "message":format!("Could not claim queued turn: {message}"),
                });
                if let Some(group) = &claim.group {
                    payload["group_round_id"] = json!(group.round);
                }
                if report_failure {
                    self.emit_scoped_locked(session, sid, &mut view, "error", payload.clone(), EventScope::Session);
                }
                if retain_failure {
                    view.queued_claim_failure = Some(payload);
                }
            }
        };
        let claim = match attempt {
            Ok(Some(claim)) => claim,
            Ok(None) => return Ok(None),
            Err(index) => {
                failed(&next.receipts[index], format_args!("{}", Refusal::StaleWorkspace.message()));
                return Ok(None);
            }
        };
        next.persist(&session.writer, None).inspect_err(|error| failed(&claim.head, format_args!("{error:#}")))?;
        view.authority = next;
        view.revision += 1;
        self.skill_curator.note_activity();
        Self::begin(&mut view, &claim.head, self.shutdown.child_token());
        Ok(Some(claim))
    }

    #[cfg(test)]
    pub(super) async fn spawn_worker(self: &Arc<Self>, session: Arc<LiveSession>, first: Claim) {
        self.register_worker(session, first);
    }

    fn register_worker(self: &Arc<Self>, session: Arc<LiveSession>, first: Claim) {
        let mut tasks = lock(&self.turns);
        tasks.retain(|t| !t.is_finished());
        let owner = self.clone();
        tasks.push(tokio::spawn(async move {
            let mut claim = first;
            loop {
                let config = if let Some(provider) = claim.head.channel.as_ref().and_then(|channel| channel.provider.clone()) {
                    provider
                } else {
                    let current = lock(&session.config).clone();
                    claim.head.bound_route(owner.library.root(), current)
                        .map(|route| route.config)
                        .unwrap_or_else(|_| provider_catalog::changed_provider(claim.head.model.clone()))
                };
                let cancel = lock(&session.view)
                    .cancel
                    .clone()
                    .expect("claimed turn has cancellation token");
                let cont = owner
                    .clone()
                    .run_turn(session.clone(), config, claim, cancel)
                    .await;
                // The turn ended: a key rotation deferred while it ran
                // applies now, ahead of claiming the next receipt.
                owner.apply_pending_rotation(&session);
                if !cont {
                    break;
                }
                let claimed = {
                    let _admissions = lock(&owner.admissions);
                    owner.claim_next(&session, QueueClaimSource::Worker)
                };
                match claimed {
                    Ok(Some(next)) => claim = next,
                    Ok(None) | Err(_) => break,
                }
            }
        }));
    }

    fn queue_parked_receipt(
        &self, next: &mut Authority, index: usize, peer: &Peer, summary: &SessionSummary,
    ) -> Result<Receipt, RpcError> {
        let mut root = next.receipts[index].clone();
        if next.unverified_background(&root) {
            return Err(teams::denied());
        }
        root.member_turn = self.refresh_member_turn(root.member_turn.as_ref(), peer, summary)?;
        if let Some(login) = peer.verified_identity.as_ref()
            && root.verified_login.as_ref().is_some_and(|prior| prior.identity() == login.identity())
        {
            root.verified_login = Some(login.clone());
        }
        if let Some(member) = &root.group {
            member.check_owner(&self.library, summary.bot.as_deref())
                .map_err(|_| RpcError::invalid("The original group member is unavailable. The prompt remains parked"))?;
        }
        root.status = "queued".into();
        if root.model.is_empty() { root.model = self.provider().model.clone(); }
        let mut children = Vec::new();
        if let Some(group_id) = summary.bot.as_deref().and_then(|bot| bot.strip_prefix("group:"))
            && root.group.is_none() {
            let group = self.library.groups().map_err(RpcError::internal)?.into_iter().find(|group| group.id == group_id)
                .ok_or_else(|| RpcError::new(4004, "not_found", "Group no longer exists; the prompt remains parked"))?;
            if group.members.is_empty() { return Err(RpcError::invalid("Group has no members; the prompt remains parked")); }
            let bots = self.library.registered_bots().map_err(RpcError::internal)?;
            let members = GroupMember::capture(&group, &bots, &root.id, &summary.title)
                .ok_or_else(|| RpcError::invalid("Group member no longer exists; the prompt remains parked"))?;
            let pending = next.receipts.iter().filter(|receipt| receipt.status != "terminal").count();
            if pending + members.len() - 1 > 51 { return Err(RpcError::new(4001, "queue_full", "Group round exceeds the queue limit; the prompt remains parked")); }
            if next.receipts.iter().skip(index + 1).any(|receipt| receipt.status == "terminal") {
                return Err(RpcError::unsupported("Cannot expand this legacy group prompt without changing completed receipts; the prompt remains parked"));
            }
            root.group = members.first().cloned();
            for (offset, member) in members.into_iter().skip(1).enumerate() {
                let display = &member.display;
                let mut child = root.clone();
                child.id = new_id();
                child.input_id = Some(format!("group-child:{}:legacy-{}", root.id, offset + 1));
                child.text = format!("\u{2063}{display}\u{2063}@{display} — your turn. Reply to the group's last message in your own voice; the earlier replies above are from the other members.");
                child.original_text_digest = None;
                child.rewound_attachments_digest = None;
                child.attachments.clear();
                child.group = Some(member);
                children.push(child);
            }
        }
        next.receipts[index] = root.clone();
        let expanded = !children.is_empty();
        for (offset, child) in children.into_iter().enumerate() { next.receipts.insert(index + 1 + offset, child); }
        // Pending positions may shift; completed receipt sequences stay fixed.
        if expanded {
            let mut sequence = root.sequence;
            for receipt in next.receipts.iter_mut().skip(index + 1) { sequence += 1; receipt.sequence = sequence; }
        }
        Authority::release_parked_claims(next, index);
        Ok(root)
    }

    pub(super) async fn resume_parked(self: &Arc<Self>, params: &Value, peer: &Peer) -> RpcResult {
        if !peer.canonical {
            return Err(RpcError::unsupported("A native session is required"));
        }
        let session = self.attached(params, peer).await?;
        let summary = lock(&session.summary).clone();
        let _roster = self.lock_admission_roster(&summary, "This bot no longer exists; the prompt remains parked").await?;
        let sid = summary.id.clone();
        let id = required_string(params, "admission_id")?;
        let result = {
            let _admissions = lock(&self.admissions);
            let settings = lock(&session.settings);
            let mut view = lock(&session.view);
            peer.check_native_route(&view)?;
            if view.authority.route.hosted_room.is_some() {
                return Err(stale_route(&view));
            }
            let mut next = view.authority.clone();
            let index = next.receipts.iter().position(|receipt| receipt.id == id)
                .ok_or_else(|| RpcError::new(4004, "not_found", "No such admission"))?;
            if !next.route.matches_receipt(&next.receipts[index]) {
                return Err(stale_route(&view));
            }
            next.receipts[index].check_controller(peer)?;
            if next.receipts[index].status != "parked" {
                return Ok(next.receipts[index].value(&self.profile_id, &sid, self.authority_epoch, false));
            }
            if !next.receipts[index].matches_workspace(&settings) {
                return Err(stale_workspace(&view));
            }
            self.require_admission()?;
            let root = self.queue_parked_receipt(&mut next, index, peer, &summary)?;
            let result = root.value(&self.profile_id, &sid, self.authority_epoch, false);
            if peer.member.is_some() {
                let actions: &[&str] = if root.attachments.is_empty() {
                    &["resume_parked_turn", "use_session"]
                } else {
                    &["resume_parked_turn", "use_session", "attach_files"]
                };
                self.member_session_publication(peer.member, &summary, actions, || {
                    next.persist(&session.writer, None).map_err(RpcError::internal)
                })?;
            } else {
                self.publish_member_turn(root.member_turn.as_ref(), || next.persist(&session.writer, None))
                    .map_err(|_| teams::denied())?.map_err(RpcError::internal)?;
            }
            view.authority = next;
            view.revision += 1;
            result
        };
        self.start_next_for(session.clone(), Some(peer)).map_err(RpcError::internal)?;
        self.emit(&session, "session.info", self.info(&session));
        Ok(result)
    }

    /// `prompt.resume_queue`: release every admission `session.interrupt`
    /// parked when it held the queue, then let the FIFO run through the
    /// same claim path `resume_parked` wakes. A no-op answering the
    /// current handle when nothing is parked; the canonical handle is
    /// the `session.interrupt` result shape. Member turns in the
    /// released set are refreshed and re-published exactly as the
    /// per-admission twin does before the write lands.
    pub(super) async fn resume_queue(self: &Arc<Self>, params: &Value, peer: &Peer) -> RpcResult {
        if !peer.canonical {
            return Err(RpcError::unsupported("A native session is required"));
        }
        let session = self.attached(params, peer).await?;
        let summary = lock(&session.summary).clone();
        let _roster = self.lock_admission_roster(&summary, "This bot no longer exists; the queue remains parked").await?;
        let sid = summary.id.clone();
        let should_wake = {
            let _admissions = lock(&self.admissions);
            let settings = lock(&session.settings);
            let mut view = lock(&session.view);
            peer.check_native_route(&view)?;
            if view.authority.route.hosted_room.is_some() {
                return Err(stale_route(&view));
            }
            let retry_claim = view.failed_queue_head().is_some();
            if let Some(head) = view.failed_queue_head() {
                head.check_controller(peer)?;
                if !head.matches_workspace(&settings) {
                    return Err(stale_workspace(&view));
                }
            }
            let parked: Vec<String> = view.authority.receipts.iter()
                .filter(|receipt| receipt.status == "parked")
                .map(|receipt| receipt.id.clone()).collect();
            if parked.is_empty() {
                if retry_claim {
                    self.require_admission()?;
                }
                retry_claim
            } else {
                self.require_admission()?;
                let mut next = view.authority.clone();
                if next.next_receipt()
                    .is_some_and(|head| !next.route.matches_receipt(head))
                    || next.receipts.iter().any(|receipt| receipt.status == "parked" && !next.route.matches_receipt(receipt))
                {
                    return Err(stale_route(&view));
                }
                let mut actions: Vec<&str> = vec!["resume_parked_turn", "use_session"];
                for id in &parked {
                    // A legacy group root can insert members and shift the following indices.
                    let index = next.receipts.iter().position(|receipt| &receipt.id == id)
                        .expect("expanding a parked round retains the other parked receipts");
                    next.receipts[index].check_controller(peer)?;
                    if !next.receipts[index].matches_workspace(&settings) {
                        return Err(stale_workspace(&view));
                    }
                    let receipt = self.queue_parked_receipt(&mut next, index, peer, &summary)?;
                    if !receipt.attachments.is_empty() && !actions.contains(&"attach_files") {
                        actions.push("attach_files");
                    }
                }
                if peer.member.is_some() {
                    self.member_session_publication(peer.member, &summary, &actions, || {
                        next.persist(&session.writer, None).map_err(RpcError::internal)
                    })?;
                } else {
                    // Every released member turn must still publish under
                    // the current policy revision before the write lands;
                    // the claim path rechecks each turn again as it runs.
                    for id in &parked {
                        let member = next.receipts.iter().find(|receipt| &receipt.id == id)
                            .and_then(|receipt| receipt.member_turn.clone());
                        self.publish_member_turn(member.as_ref(), || ())
                            .map_err(|_| teams::denied())?;
                    }
                    next.persist(&session.writer, None).map_err(RpcError::internal)?;
                }
                view.authority = next;
                view.revision += 1;
                true
            }
        };
        if should_wake {
            self.start_next_for(session.clone(), Some(peer)).map_err(RpcError::internal)?;
            self.emit(&session, "session.info", self.info(&session));
        }
        let view = lock(&session.view);
        let state = if view.running {
            "running"
        } else if view.authority.receipts.iter().any(|receipt| receipt.status != "terminal") {
            "waiting"
        } else {
            "idle"
        };
        Ok(json!({"ref":{"profile_id":self.profile_id,"session_id":sid},"instance_id":self.instance_id,"authority_epoch":self.authority_epoch,
            "revision":view.revision,"execution_generation":view.generation,"execution_state":state}))
    }

    pub(super) async fn resolve_unknown(
        self: &Arc<Self>,
        params: &Value,
        peer: &Peer,
    ) -> RpcResult {
        if !peer.canonical {
            return Err(RpcError::unsupported(
                "Resolving unknown work requires a native session",
            ));
        }
        let session = self.attached(params, peer).await?;
        let summary = lock(&session.summary).clone();
        let sid = summary.id.clone();
        let id = required_string(params, "admission_id")?;
        let generation = params["execution_generation"]
            .as_u64()
            .ok_or_else(|| RpcError::invalid("execution_generation is required"))?;
        let result = {
            let mut view = lock(&session.view);
            if view.authority.route.hosted_room.is_some() {
                if !peer.local_native {
                    return Err(stale_route(&view));
                }
            } else {
                peer.check_native_route(&view)?;
            }
            let mut next = view.authority.clone();
            let receipt = next
                .receipts
                .iter()
                .find(|r| r.id == id)
                .cloned()
                .ok_or_else(|| RpcError::new(4004, "not_found", "No such admission"))?;
            if !next.route.matches_receipt(&receipt) {
                return Err(stale_route(&view));
            }
            if receipt.generation != generation {
                return Err(RpcError::fenced(
                    "stale_generation",
                    "Admission generation has changed",
                    &view,
                ));
            }
            receipt.check_controller(peer)?;
            if receipt.status == "terminal"
                && receipt
                    .result
                    .as_ref()
                    .is_some_and(|v| v["unknown_execution"] == true)
            {
                return Ok(receipt.value(&self.profile_id, &sid, self.authority_epoch, true));
            }
            if receipt.status != "unknown" {
                return Err(RpcError::new(
                    4001,
                    "invalid_state",
                    "The admission is not unknown",
                ));
            }
            let mut engine = session.engine.try_lock().map_err(|_| RpcError::fenced("session_busy","Owner is still using the engine",&view))?;
            let mut history = engine.history().clone();
            if let Some(turn) = receipt.turn_index.and_then(|n| history.turns.get_mut(n))
                && turn.status == Status::Running
            {
                turn.status = Status::Interrupted;
            }
            // Every unknown member of the one execution resolves together; the answer
            // is the member the client asked about.
            let result = next.resolve_unknown_execution(&receipt.id)
                .expect("the requested unknown member resolves")
                .value(&self.profile_id, &sid, self.authority_epoch, true);
            let round = receipt.group.as_ref().map(|group| group.round.clone());
            let occurrence = receipt.loop_occurrence.clone();
            if let Some(round) = round { next.cancel_group(&round); }
            if let Some(occurrence) = occurrence
                && let Some(state) = next.session_loop.as_mut()
            {
                state.settle(&occurrence, "unknown", "", None, chrono::Utc::now().timestamp_millis());
            }
            self.member_session_publication(peer.member, &summary, &["resolve_unknown_turn"], || {
                next.persist(&session.writer, Some(&history)).map_err(RpcError::internal)
            })?;
            self.readiness.settled_reply(&sid);
            engine.accept_committed_history(history.clone());
            view.history = history;
            view.authority = next;
            view.revision += 1;
            result
        };
        self.emit(&session, "session.info", self.info(&session));
        self.start_next_for(session, Some(peer)).map_err(RpcError::internal)?;
        Ok(result)
    }
}

#[cfg(test)]
mod publication_tests;
