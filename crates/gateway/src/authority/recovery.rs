//! Scan durable queues on a worker before admitting recovered work on the gateway runtime.
use super::*;

impl Receipt {
    // A legacy Teams key identifies member work but cannot prove its grant.
    fn unverified_member_background(&self) -> bool {
        !self.internal_background && self.submitter.is_none() && self.member_turn.is_none()
            && matches!(&self.actor, Some(EffectActor::Producer { class }) if class == "delegated")
            && self.input_id.as_deref().is_some_and(|id| id.starts_with("teams:"))
    }

    fn restore_workspace(&mut self, dir: &Path, relocated_from: Option<&Path>) -> bool {
        let saved = self.workspace.as_deref().map(Path::new);
        // Before the marker existed, only the old path moved by session settings is evidence.
        let moved = relocated_from.is_some() && saved == relocated_from;
        if (self.session_workspace || moved) && !session_workspace(saved, dir) {
            self.workspace = Some(dir.join("workspace").to_string_lossy().into_owned());
            self.session_workspace = true;
            return true;
        }
        false
    }
}

impl View {
    /// A new submission can wait behind a failed claim, but cannot retry it.
    pub(super) fn can_claim_on_submit(&self, settings: &Settings) -> Result<bool, RpcError> {
        if let Some(head) = self.failed_queue_head() {
            if !head.matches_workspace(settings) {
                return Err(stale_workspace(self));
            }
            return Ok(false);
        }
        Ok(!self.running)
    }
}

impl Authority {
    // Group children have their own keys. Their original Teams key belongs to
    // the round root, which may already be terminal when recovery starts.
    pub(super) fn unverified_background(&self, receipt: &Receipt) -> bool {
        receipt.unverified_member_background() || receipt.group.as_ref().is_some_and(|member| {
            !member.first && self.round_receipts(&member.round).next().is_some_and(Receipt::unverified_member_background)
        })
    }

    pub(super) fn restore_queue_bindings(&mut self, dir: &Path, relocated_from: Option<&Path>) -> bool {
        let mut changed = false;
        for index in 0..self.receipts.len() {
            let receipt = &self.receipts[index];
            if !matches!(receipt.status.as_str(), "queued" | "parked") {
                continue;
            }
            if receipt.status == "queued" && self.unverified_background(receipt) {
                self.receipts[index].status = "parked".into();
                changed = true;
            }
            changed |= self.receipts[index].restore_workspace(dir, relocated_from);
        }
        changed
    }
}

impl Shared {
    pub(crate) async fn recover_queued(self: &Arc<Self>) -> Result<()> {
        for (id, inspection) in inspect_queues(self.library.clone(), self.hosted_rooms).await? {
            let result = match inspection {
                Ok(false) => continue,
                Ok(true) => match self.session(&id).await {
                    Ok(session) => self.start_next(session),
                    Err(error) => Err(anyhow::anyhow!(error.message)),
                },
                Err(error) => Err(error),
            };
            if let Err(error) = result {
                self.readiness.record_degradation(
                    "storage",
                    "session_recovery_failed",
                    "Review the saved sessions that could not be recovered.",
                );
                eprintln!("Skipped the queue of conversation {id}: {error:#}");
            }
        }
        Ok(())
    }
}

async fn inspect_queues(
    library: Library,
    hosted_rooms: bool,
) -> Result<Vec<(String, Result<bool>)>> {
    tokio::task::spawn_blocking(move || {
        let summaries = library.authority_sessions()?;
        let mut authorities = mercury_engine::AuthorityReader::open(library.root());
        Ok(summaries
            .into_iter()
            .map(|summary| {
                let authority = authorities.read(&summary.directory);
                let queued = needs_recovery(&summary.directory, authority, hosted_rooms);
                (summary.id, queued)
            })
            .collect())
    })
    .await?
}

fn needs_recovery(
    directory: &Path,
    authority: Result<Option<Value>>,
    hosted_rooms: bool,
) -> Result<bool> {
    let settings = Settings::read(directory)?;
    if settings.channel_route.is_some() || settings.is_telegram_session() {
        return Ok(false);
    }
    let Some(authority) = authority? else {
        return Ok(false);
    };
    let authority: Authority = serde_json::from_value(authority)?;
    let Some(head) = authority.next_receipt() else {
        return Ok(false);
    };
    if authority
        .route
        .check_hosted_execution(hosted_rooms)
        .is_err()
    {
        return Ok(true);
    }
    if head.status != "queued" {
        return Ok(false);
    }
    ensure!(
        authority.route.matches_receipt(head),
        "Queued admission belongs to an obsolete session route"
    );
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn receipt(id: &str, status: &str) -> Value {
        json!({
            "id": id, "input_id": null, "text": "saved", "attachments": [],
            "model": "fixture", "options": {}, "sequence": 1, "generation": 0,
            "status": status, "outcome": null, "result": null, "turn_index": null,
            "admitted_ns": 1
        })
    }

    fn authority(receipts: Vec<Value>) -> Value {
        json!({"version": 1, "generation": 0, "receipts": receipts})
    }

    fn write_authority(summary: &SessionSummary, authority: &Value, turns: usize) {
        let (writer, mut history) = ConversationWriter::open(&summary.directory).unwrap();
        for index in 0..turns {
            history.turns.push(mercury_engine::Turn {
                attachments: vec![],
                prompt: format!("prompt {index} {}", "x".repeat(200)),
                context: String::new(),
                model: "fixture".into(),
                entries: vec![],
                status: mercury_engine::Status::Complete,
                message_times: vec![],
            });
        }
        writer.commit(Some(&history), authority).unwrap();
    }

    fn corrupt(profile: &Path, sql: &str, id: &str) {
        rusqlite::Connection::open(profile.join("mercury.db"))
            .unwrap()
            .execute(sql, [format!("sessions/{id}")])
            .unwrap();
    }

    #[tokio::test]
    async fn queue_inspection_covers_hidden_bot_group_and_reports_damaged_chats() {
        let root = tempfile::tempdir().unwrap();
        let library = Library::open(root.path()).unwrap();
        let normal = library.create_session(None, Some("Normal")).unwrap();
        let hidden = library
            .create_client_session(None, "Hidden", None, true, |_, _| Ok(()))
            .unwrap();
        let ada = library.create_bot("Ada", "", "", "").unwrap();
        let bot = library.bot_chat(&ada.name).unwrap();
        let grace = library.create_bot("Grace", "", "", "").unwrap();
        let group = library
            .create_group("Review", &[ada.name, grace.name])
            .unwrap();
        let group_chat = library.group_chat(&group.id).unwrap();
        let terminal = library.create_session(None, Some("Done")).unwrap();
        let parked = library.create_session(None, Some("Parked")).unwrap();
        let channel = library.create_session(None, Some("Channel")).unwrap();
        let plain = library.create_session(None, Some("Plain")).unwrap();
        let damaged = library.create_session(None, Some("Damaged")).unwrap();
        let obsolete = library.create_session(None, Some("Obsolete")).unwrap();
        let hosted = library.create_session(None, Some("Hosted")).unwrap();

        let queued = authority(vec![receipt("queued-receipt", "queued")]);
        for summary in [&normal, &hidden, &bot, &group_chat] {
            write_authority(summary, &queued, 3);
        }
        write_authority(&terminal, &authority(vec![receipt("done", "terminal")]), 2);
        write_authority(&parked, &authority(vec![receipt("parked", "parked")]), 1);
        write_authority(&channel, &queued, 1);
        Settings {
            channel_route: Some("channel:test".into()),
            ..Default::default()
        }
        .save(&channel.directory)
        .unwrap();
        write_authority(&obsolete, &queued, 1);
        write_authority(&hosted, &queued, 1);
        corrupt(
            root.path(),
            "UPDATE conversations SET authority = '{\"version\":1,\"generation\":1,\"route\":{\"generation\":2},\"receipts\":null}' WHERE id = ?1",
            &obsolete.id,
        );
        corrupt(
            root.path(),
            "UPDATE conversations SET authority = '{\"version\":1,\"generation\":0,\"route\":{\"generation\":1,\"hosted_room\":{\"expires_at_ms\":0}},\"receipts\":null}' WHERE id = ?1",
            &hosted.id,
        );
        corrupt(
            root.path(),
            "UPDATE conversations SET authority = '{' WHERE id = ?1",
            &damaged.id,
        );
        corrupt(
            root.path(),
            "UPDATE turns SET body = '{' WHERE conversation = ?1",
            &hidden.id,
        );
        corrupt(
            root.path(),
            "UPDATE turns SET body = '{' WHERE conversation = ?1",
            &terminal.id,
        );

        let rows: std::collections::HashMap<_, _> = inspect_queues(library, false)
            .await
            .unwrap()
            .into_iter()
            .collect();
        for summary in [&normal, &hidden, &bot, &group_chat, &hosted] {
            assert!(
                matches!(rows.get(&summary.id), Some(Ok(true))),
                "{} should need recovery: {:?}",
                summary.title,
                rows.get(&summary.id).as_ref().map(|row| row.as_ref().map_err(|e| e.to_string()))
            );
        }
        for summary in [&terminal, &parked, &channel, &plain] {
            assert!(
                matches!(rows.get(&summary.id), Some(Ok(false))),
                "{} should not need recovery",
                summary.title
            );
        }
        assert!(matches!(rows.get(&damaged.id), Some(Err(_))));
        assert!(matches!(rows.get(&obsolete.id), Some(Err(_))));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn catalog_contention_during_recovery_yields_the_gateway_thread() {
        let root = tempfile::tempdir().unwrap();
        let library = Library::open(root.path()).unwrap();
        let lock = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(root.path().join("library.lock"))
            .unwrap();
        fs2::FileExt::lock_exclusive(&lock).unwrap();
        let (release, wait) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let yielded = wait.recv_timeout(std::time::Duration::from_secs(5)).is_ok();
            drop(lock);
            yielded
        });
        let (rows, _) = tokio::join!(biased; inspect_queues(library, false), async { let _ = release.send(()); });
        assert!(
            holder.join().unwrap(),
            "the scan blocked the only runtime thread"
        );
        assert!(rows.unwrap().is_empty());
    }
}

// Delegated background submissions. A member's answer arrives over a Teams ticket, so the
// receipt records the member and the verified account that ticket proved; the claim
// resolves that permission again before the text runs.
impl Shared {
    pub(crate) async fn submit_background_rpc(self: &Arc<Self>, params: &Value, peer: &Peer) -> RpcResult {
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
        let session = self.attached(params, peer).await?;
        if text.is_empty() || text.len() > MAX_PROMPT_BYTES {
            return Err(RpcError::invalid(
                "Enter a message or a staged attachment within the prompt limit",
            ));
        }
        let submission_id = optional_string(params, "submission_id")?
            .or(optional_string(params, "input_id")?)
            .map(str::to_owned)
            .unwrap_or_else(|| format!("bg_{}", &new_id()[..6]));
        if submission_id.is_empty() || submission_id.len() > 256 {
            return Err(RpcError::invalid(
                "submission identity must contain 1-256 bytes",
            ));
        }
        let (input_id, submitter) = if let Some(actor) = peer.member {
            let summary = lock(&session.summary).clone();
            self.authorize_member_session(&actor, &summary, &["use_session"])?;
            // The member is taken from the ticket that admitted this socket, never from
            // the submission ID the client sends, and the claim rechecks it.
            let identity = peer
                .verified_identity
                .as_ref()
                .ok_or_else(|| RpcError::new(4001, "untrusted_submitter", "A member submission needs a verified sign-in"))?
                .identity()
                .clone();
            let input_id = format!("teams:{}:{submission_id}", actor.member());
            if input_id.len() > 256 {
                return Err(RpcError::invalid("Invalid background submission"));
            }
            (input_id, Some(Submitter { member: actor.member().to_string(), identity }))
        } else {
            (submission_id.clone(), None)
        };
        let receipt = self
            .admit(session, text, Vec::new(), Some(input_id), true, &Default::default(), AdmissionOrigin::Background {
                inbound: false, unattended: false, scheduled_route: None, submitter, client: Some(peer),
            }, None, None)
            .await?;
        let mut result = if peer.canonical {
            receipt
        } else {
            json!({"status":"streaming","admission_id":receipt["admission_id"]})
        };
        result["task_id"] = json!(submission_id);
        Ok(result)
    }

    pub(crate) async fn submit_background(self: &Arc<Self>, session: Arc<LiveSession>, text: String, submission_id: String, unattended: bool, scheduled_route: Option<&provider_catalog::Selection>, submitter: Option<Submitter>) -> RpcResult {
        self.submit_background_attachments(session, text, Vec::new(), submission_id, unattended, scheduled_route, submitter).await
    }

    /// Keep the authenticated operator on the native receipt. Only observable
    /// background requests may wait for the operator's native approval.
    pub(crate) async fn submit_inbound(
        self: &Arc<Self>, session: Arc<LiveSession>, text: String, attachments: Vec<Attachment>,
        submission_id: String, peer: &Peer, unattended: bool,
    ) -> RpcResult {
        Attachment::validate_set(&attachments).map_err(|error| RpcError::invalid(error.to_string()))?;
        let origin = AdmissionOrigin::Background {
            inbound: true, unattended, scheduled_route: None, submitter: None, client: Some(peer),
        };
        self.admit(session, text, attachments, Some(submission_id), true, &Default::default(), origin, None, None).await
    }

    pub(crate) async fn submit_background_attachments(
        self: &Arc<Self>, session: Arc<LiveSession>, text: String, attachments: Vec<Attachment>,
        submission_id: String, unattended: bool, scheduled_route: Option<&provider_catalog::Selection>,
        submitter: Option<Submitter>,
    ) -> RpcResult {
        Attachment::validate_set(&attachments).map_err(|error| RpcError::invalid(error.to_string()))?;
        if (text.trim().is_empty() && attachments.is_empty()) || text.len() > MAX_PROMPT_BYTES || submission_id.is_empty() || submission_id.len() > 256 {
            return Err(RpcError::invalid("Invalid background submission"));
        }
        let origin = AdmissionOrigin::Background { inbound: false, unattended, scheduled_route, submitter, client: None };
        self.admit(session, text, attachments, Some(submission_id), true, &Default::default(), origin, None, None).await
    }

    /// Whether a submission's trusted submitter still holds this conversation.
    ///
    /// A receipt without a recorded submitter was admitted by this profile's own operator
    /// or producer and keeps its claim; a member's receipt is resolved again against the
    /// current policy, so a revoked member never runs their text.
    pub(super) fn submitter_admits(&self, summary: &SessionSummary, receipt: &Receipt) -> bool {
        let Some(submitter) = receipt.submitter.as_ref() else {
            return true;
        };
        let Some(actor) = self.auth.teams.admit(&submitter.identity.policy_binding()) else {
            return false;
        };
        actor.member().to_string() == submitter.member
            && self.authorize_member_session(&actor, summary, &["use_session"]).is_ok()
    }

    /// Settle queued background work whose submitter lost this conversation, so the
    /// queue advances to the next sender instead of running text for a lost actor.
    pub(super) fn settle_unadmitted_queue(
        writer: &ConversationWriter, view: &mut View, admits: &dyn Fn(&Receipt) -> bool,
    ) -> Result<()> {
        let mut next = view.authority.clone();
        if next.refuse_unadmitted_submitters(admits) {
            next.persist(writer, None)?;
            view.authority = next;
            view.revision += 1;
        }
        Ok(())
    }
}

pub(super) struct PrePromptOutcome {
    pub(super) session: Arc<LiveSession>,
    pub(super) routing: Option<receipt::RouteMetadata>,
    pub(super) pending: Option<prompt_hooks::PendingRoutedSubmission>,
    pub(super) fence: Option<SubmissionFence>,
}

pub(super) fn finish_submit_reply(canonical: bool, receipt: Value) -> RpcResult {
    if canonical {
        Ok(receipt)
    } else {
        let status = if matches!(receipt["status"].as_str(), Some("queued" | "parked")) {
            "queued"
        } else {
            "streaming"
        };
        Ok(json!({"status": status, "admission_id": receipt["admission_id"]}))
    }
}

fn is_routable_settings(settings: &Settings) -> bool {
    settings.channel_route.is_none() && !settings.is_telegram_session()
}

fn hook_scope_label(settings: &Settings) -> &'static str {
    if settings.channel_route.is_some() {
        "channel"
    } else if settings.source == "scheduled" {
        "scheduled"
    } else {
        "local"
    }
}

fn copy_attachments(
    origin: &LiveSession,
    target: &LiveSession,
    attachments: &mut [Attachment],
    local_native: bool,
) -> Result<(), RpcError> {
    if attachments.is_empty() {
        return Ok(());
    }
    let staged_keys: Vec<(String, Attachment)> = {
        let view = lock(&origin.view);
        view.authority
            .staged
            .iter()
            .filter(|(_, item)| attachments.contains(item))
            .map(|(key, item)| (key.clone(), item.clone()))
            .collect()
    };
    let mut copied = Vec::with_capacity(attachments.len());
    for file in attachments.iter() {
        let bytes = file
            .data(&origin.dir)
            .map_err(|e| RpcError::invalid(e.to_string()))?;
        let captured = Attachment::capture_bytes(&target.dir, file.name.clone(), &bytes)
            .map_err(|e| RpcError::invalid(e.to_string()))?;
        copied.push(captured);
    }
    if !local_native {
        let mut target_view = lock(&target.view);
        for (key, orig_item) in staged_keys {
            if let Some(idx) = attachments.iter().position(|item| item == &orig_item) {
                target_view.authority.staged.insert(key, copied[idx].clone());
            }
        }
    }
    for (slot, captured) in attachments.iter_mut().zip(copied) {
        *slot = captured;
    }
    Ok(())
}

impl SubmissionFence {
    pub(super) fn check(&self, owner: &Shared, view: &View) -> Result<(), RpcError> {
        if self.instance != owner.instance_id {
            return Err(RpcError::fenced("owner_changed", "The gateway restarted; reconnect before sending", view));
        }
        if self.revision != view.revision || self.generation != view.generation {
            return Err(RpcError::fenced("revision_conflict", "Session settings changed; reconnect before sending", view));
        }
        Ok(())
    }
}

impl Shared {
    async fn runtime_for_summary(
        &self,
        summary: &SessionSummary,
    ) -> Option<Arc<mercury_engine::plugins::PluginRuntime>> {
        let profile = match summary.bot.as_deref() {
            Some(name) if !name.starts_with("group:") => self.library.bot_session_profile(name).ok()?,
            _ => self.library.root().to_owned(),
        };
        Some(self.plugin_runtime(&profile).await)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn run_pre_prompt_submit(
        self: &Arc<Self>,
        origin: Arc<LiveSession>,
        peer: Option<&Peer>,
        text: &str,
        attachments: &mut [Attachment],
        input: Option<&str>,
        queue: bool,
        interrupting: bool,
        local_native: bool,
        fence: Option<SubmissionFence>,
        route_generation: Option<u64>,
        params: &Value,
    ) -> Result<PrePromptOutcome, RpcError> {
        let _hooks = stage_timings::stage(StageName::AdmissionHooks);
        let keep = |session, fence| Ok(PrePromptOutcome { session, routing: None, pending: None, fence });
        let origin_summary = lock(&origin.summary).clone();
        let origin_sid = origin_summary.id.clone();
        if let Some(sub_id) = input {
            let cached = self.routed_submissions.lock().await.get(&origin_sid, sub_id);
            if let Some((target_sid, metadata)) = cached {
                let (session, routing, pending) = self
                    .replay_redirected(origin, peer, target_sid, metadata, attachments, local_native)
                    .await?;
                return Ok(PrePromptOutcome { session, routing, pending, fence: None });
            }
        }
        let skip = params["skip_routing"].as_bool().unwrap_or(false);
        if skip || queue || interrupting || text.is_empty() {
            return keep(origin, fence);
        }
        let (routable_origin, scope_label, cwd) = {
            let settings = lock(&origin.settings);
            (is_routable_settings(&settings), hook_scope_label(&settings), settings.cwd.clone())
        };
        // Existing receipts must go through normal replay, even if a plugin was enabled later.
        let known = input.is_some_and(|id| lock(&origin.view).authority.receipts.iter()
            .any(|r| r.peer_admission.is_none() && r.input_id.as_deref() == Some(id)));
        if !routable_origin || known {
            return keep(origin, fence);
        }
        let Some(runtime) = self.runtime_for_summary(&origin_summary).await else {
            return keep(origin, fence);
        };
        let plugins = runtime.hook_plugins("pre_prompt_submit").await;
        if plugins.is_empty() {
            return keep(origin, fence);
        }
        // The sender's fence applies to the original chat, not the plugin's destination.
        let check_origin = || {
            let view = lock(&origin.view);
            if let Some(fence) = &fence { fence.check(self, &view)?; }
            if !view.authority.route.is_native()
                || view.authority.route.generation != route_generation.unwrap_or_else(initial_route_generation)
            {
                return Err(stale_route(&view));
            }
            Ok(())
        };
        check_origin()?;
        let kwargs = self.pre_prompt_kwargs(&origin, &origin_summary, peer, text, !attachments.is_empty());
        let workspace = cwd.unwrap_or_else(|| origin.dir.join("workspace"));
        let context = runtime.hook_context(&origin_sid, &workspace, scope_label);
        let config = lock(&origin.config).clone();
        let action = Self::eval_pre_prompt_plugins(&plugins, config, kwargs, context).await;
        check_origin()?;
        let (session, routing, pending) = Box::pin(
            self.apply_hook_action(origin, &origin_summary, peer, attachments, input, local_native, action),
        )
        .await?;
        let next_fence = if routing.is_some() { None } else { fence };
        Ok(PrePromptOutcome { session, routing, pending, fence: next_fence })
    }

    fn pre_prompt_kwargs(
        &self,
        origin: &LiveSession,
        origin_summary: &SessionSummary,
        peer: Option<&Peer>,
        text: &str,
        has_attachments: bool,
    ) -> Value {
        let turn_count = lock(&origin.view).history.turns.len();
        let candidates = self.hook_candidate_sessions(origin_summary, peer, has_attachments);
        json!({
            "session_id": origin_summary.id,
            "session_title": origin_summary.title,
            "text": text,
            "has_attachments": has_attachments,
            "project_id": origin_summary.project_id,
            "turn_count": turn_count,
            "candidate_sessions": candidates,
        })
    }

    pub(super) fn hook_candidate_sessions(
        &self,
        origin_summary: &SessionSummary,
        peer: Option<&Peer>,
        has_attachments: bool,
    ) -> Vec<Value> {
        let Ok(rows) = self.library.scoped_sessions(origin_summary) else {
            return Vec::new();
        };
        rows.into_iter()
            .filter(|row| row.id != origin_summary.id && !row.archived && prompt_hooks::same_scope(origin_summary, row))
            .filter(|row| peer.and_then(Peer::grant).is_none_or(|g| g.sessions.contains(&row.id)))
            .filter(|row| self.member_can_use_target(peer, row, has_attachments))
            .take(prompt_hooks::MAX_CANDIDATE_SESSIONS)
            .map(prompt_hooks::candidate_entry)
            .collect()
    }

    async fn eval_pre_prompt_plugins(
        plugins: &[mercury_engine::plugins::PythonPlugin],
        config: Config,
        kwargs: Value,
        context: Value,
    ) -> prompt_hooks::HookAction {
        for plugin in plugins {
            let scoped = plugin.for_chat(config.clone());
            let call = scoped.invoke_hook("pre_prompt_submit", kwargs.clone(), context.clone());
            match tokio::time::timeout(prompt_hooks::HOOK_TIMEOUT, call).await {
                Ok(Ok(results)) => {
                    let action = prompt_hooks::parse_hook_results(results);
                    if action != prompt_hooks::HookAction::Continue {
                        return action;
                    }
                }
                Ok(Err(error)) => eprintln!("pre_prompt_submit hook failed ({error:#})"),
                Err(_) => eprintln!("pre_prompt_submit hook timed out"),
            }
        }
        prompt_hooks::HookAction::Continue
    }

    #[allow(clippy::too_many_arguments)]
    async fn apply_hook_action(
        self: &Arc<Self>,
        origin: Arc<LiveSession>,
        origin_summary: &SessionSummary,
        peer: Option<&Peer>,
        attachments: &mut [Attachment],
        input: Option<&str>,
        local_native: bool,
        action: prompt_hooks::HookAction,
    ) -> Result<(Arc<LiveSession>, Option<receipt::RouteMetadata>, Option<prompt_hooks::PendingRoutedSubmission>), RpcError> {
        let redirected = match action {
            prompt_hooks::HookAction::Continue => return Ok((origin, None, None)),
            prompt_hooks::HookAction::Block(message) => return Err(RpcError::invalid(message)),
            prompt_hooks::HookAction::Redirect { session_id, reason } => {
                if session_id == origin_summary.id {
                    return Ok((origin, None, None));
                }
                self.authorize_redirect_target(origin_summary, peer, !attachments.is_empty(), session_id, reason).await
            }
            prompt_hooks::HookAction::CreateSession { title, reason } => {
                self.create_redirect_session(&origin, origin_summary, peer, title, reason).await
            }
        };
        let Some((target, target_sid, metadata)) = redirected else {
            return Ok((origin, None, None));
        };
        copy_attachments(&origin, &target, attachments, local_native)?;
        if let Some(peer) = peer {
            peer.subscribe(&target, &target_sid);
        }
        let pending = input.map(|sub_id| prompt_hooks::PendingRoutedSubmission {
            origin_sid: origin_summary.id.clone(),
            submission_id: sub_id.to_owned(),
            target_sid,
            metadata: metadata.clone(),
        });
        Ok((target, Some(metadata), pending))
    }

    async fn replay_redirected(
        self: &Arc<Self>,
        origin: Arc<LiveSession>,
        peer: Option<&Peer>,
        target_sid: String,
        metadata: receipt::RouteMetadata,
        attachments: &mut [Attachment],
        local_native: bool,
    ) -> Result<(Arc<LiveSession>, Option<receipt::RouteMetadata>, Option<prompt_hooks::PendingRoutedSubmission>), RpcError> {
        let source = lock(&origin.summary).clone();
        let (target, target_sid, metadata) = self.authorize_redirect_target(
            &source, peer, !attachments.is_empty(), target_sid, metadata.reason,
        ).await.ok_or_else(|| RpcError::new(4403, "permission_denied", "Redirected session is no longer permitted"))?;
        copy_attachments(&origin, &target, attachments, local_native)?;
        if let Some(peer) = peer {
            peer.subscribe(&target, &target_sid);
        }
        Ok((target, Some(metadata), None))
    }

    async fn authorize_redirect_target(
        self: &Arc<Self>,
        origin_summary: &SessionSummary,
        peer: Option<&Peer>,
        has_attachments: bool,
        target_sid: String,
        reason: Option<String>,
    ) -> Option<(Arc<LiveSession>, String, receipt::RouteMetadata)> {
        if peer.and_then(Peer::grant).is_some_and(|g| !g.sessions.contains(&target_sid)) {
            return None;
        }
        let target_summary = self.library.session(&target_sid).ok()?;
        if target_summary.archived || !prompt_hooks::same_scope(origin_summary, &target_summary) {
            return None;
        }
        if !self.member_can_use_target(peer, &target_summary, has_attachments) {
            return None;
        }
        let session = self.session(&target_sid).await.ok()?;
        if !is_routable_settings(&lock(&session.settings)) {
            return None;
        }
        let metadata = receipt::RouteMetadata { from_session_id: origin_summary.id.clone(), reason };
        Some((session, target_sid, metadata))
    }

    async fn create_redirect_session(
        self: &Arc<Self>,
        origin: &LiveSession,
        origin_summary: &SessionSummary,
        peer: Option<&Peer>,
        title: String,
        reason: Option<String>,
    ) -> Option<(Arc<LiveSession>, String, receipt::RouteMetadata)> {
        if peer.is_some_and(Peer::scoped) || origin_summary.bot.is_some() {
            return None;
        }
        if !Self::has_session_capacity(&mut *self.sessions.lock().await) {
            return None;
        }
        let project = origin_summary.project_id.as_deref();
        let origin_settings = lock(&origin.settings).clone();
        let member = peer.and_then(|p| p.member);
        let summary = self.member_create_publication(member, project, || {
            self.library
                .create_client_session(project, &title, None, false, |created, _| {
                    let settings = Settings {
                        source: origin_settings.source.clone(),
                        channel_route: None,
                        model: origin_settings.model.clone(),
                        model_endpoint: origin_settings.model_endpoint.clone(),
                        cwd: origin_settings.cwd.clone(),
                        cwd_explicit: origin_settings.cwd_explicit,
                        cols: None,
                        creation_key: None,
                        creation_fingerprint: None,
                        creation_model: None,
                        metadata_revision: 0,
                        execution_generation: 0,
                        generation_options: origin_settings.generation_options.clone(),
                        memory_binding: origin_settings.memory_binding.clone(),
                        governed_memory: None,
                        shell_policy: origin_settings.shell_policy.clone(),
                    };
                    settings.save(&created.directory)
                })
                .map_err(RpcError::internal)
        }).ok()?;
        let session = self.session(&summary.id).await.ok()?;
        let metadata = receipt::RouteMetadata { from_session_id: origin_summary.id.clone(), reason };
        Some((session, summary.id, metadata))
    }

    pub(super) async fn record_routed_submission(&self, pending: Option<prompt_hooks::PendingRoutedSubmission>) {
        if let Some(entry) = pending {
            self.routed_submissions
                .lock()
                .await
                .insert(entry.origin_sid, entry.submission_id, entry.target_sid, entry.metadata);
        }
    }

    pub(crate) fn notify_turn_complete(
        self: &Arc<Self>,
        session: &Arc<LiveSession>,
        status: &str,
        prompt: &str,
        reply: &str,
    ) {
        if status != "complete" {
            return;
        }
        let shared = self.clone();
        let session = session.clone();
        let prompt = prompt.to_owned();
        let reply = reply.to_owned();
        self.gateway_tasks.spawn(async move {
            let summary = lock(&session.summary).clone();
            let (routable, scope_label, cwd, turn_count) = {
                let settings = lock(&session.settings);
                let turns = lock(&session.view).history.turns.len();
                (is_routable_settings(&settings), hook_scope_label(&settings), settings.cwd.clone(), turns)
            };
            if !routable {
                return;
            }
            let Some(runtime) = shared.runtime_for_summary(&summary).await else {
                return;
            };
            let plugins = runtime.hook_plugins("on_turn_complete").await;
            if plugins.is_empty() {
                return;
            }
            let kwargs = json!({
                "session_id": summary.id,
                "title": summary.title,
                "prompt": prompt,
                "reply_preview": prompt_hooks::preview_text(&reply),
                "project_id": summary.project_id,
                "turn_count": turn_count,
            });
            let workspace = cwd.unwrap_or_else(|| session.dir.join("workspace"));
            let context = runtime.hook_context(&summary.id, &workspace, scope_label);
            let config = lock(&session.config).clone();
            for plugin in plugins {
                let scoped = plugin.for_chat(config.clone());
                let call = scoped.invoke_hook("on_turn_complete", kwargs.clone(), context.clone());
                if let Err(error) = tokio::time::timeout(prompt_hooks::HOOK_TIMEOUT, call).await {
                    eprintln!("on_turn_complete hook timed out ({error})");
                }
            }
        });
    }

    fn member_can_use_target(
        &self,
        peer: Option<&Peer>,
        target_summary: &SessionSummary,
        has_attachments: bool,
    ) -> bool {
        let Some(actor) = peer.and_then(|p| p.member) else {
            return true;
        };
        let actions: &[&str] = if has_attachments {
            &["use_session", "attach_files"]
        } else {
            &["use_session"]
        };
        self.authorize_member_session(&actor, target_summary, actions).is_ok()
    }
}
