//! Gateway-owned scheduler. Durable claim, authority admission and publication
//! are separately reconciled by the run identity after an owner restart.
use super::*;
use mercury_engine::cron::{self, Claim, DeliveryStatus, Outcome, RunDelivery, RunStatus, Store};
use std::collections::{BTreeMap, HashSet};
use tokio::sync::mpsc;

pub(super) fn start(shared: Arc<Shared>, store: Store) -> JoinHandle<()> {
    let settlement = shared.admitted_operations.token();
    tokio::spawn(async move {
        let _settlement = settlement;
        let mut interval = tokio::time::interval(Duration::from_secs(15));
        let (done_tx, mut done_rx) = mpsc::unbounded_channel::<(String, bool)>();
        let mut active = HashSet::new();
        let mut workers: Vec<JoinHandle<()>> = Vec::new();
        let mut loop_checked_through = i64::MIN;
        let mut checked_at = chrono::Utc::now();
        loop {
            let now = chrono::Utc::now();
            let cron_wait = deadline_wait(&store, checked_at, now);
            let loop_wait = next_loop_deadline(loop_deadlines(&shared).unwrap_or_default(), loop_checked_through)
                .map(|at| (at - now).to_std().unwrap_or_default())
                .filter(|wait| *wait < Duration::from_secs(15));
            let soonest = cron_wait.into_iter().chain(loop_wait).min();
            let due = async { match soonest { Some(wait) => tokio::time::sleep(wait).await, None => std::future::pending().await } };
            tokio::select! {
                biased;
                _ = shared.shutdown.cancelled() => break,
                _ = shared.admission_paused.cancelled() => break,
                // A finished run frees its job and a slot. Recheck deadlines
                // which were already due while that slot was occupied.
                Some((id, succeeded)) = done_rx.recv() => {
                    active.remove(&id);
                    if !succeeded { continue; }
                },
                _ = shared.scheduler_notify.notified() => {},
                _ = interval.tick() => {},
                _ = due => {},
            };
            checked_at = chrono::Utc::now();
            // Keep the scan's cutoff. A wakeup that comes due between this scan and the next
            // timer calculation is still eligible for an immediate wake.
            loop_checked_through = checked_at.timestamp_millis();
            if let Err(error) = service_session_loops(&shared, loop_checked_through).await {
                eprintln!("scheduler session loops: {error:#}");
            }
            let claims = claim_due(&shared, &store, checked_at);
            for claim in claims {
                if !active.insert(claim.run.id.clone()) { continue; }
                let shared = shared.clone(); let store = store.clone(); let done = done_tx.clone();
                workers.retain(|worker| !worker.is_finished());
                workers.push(tokio::spawn(async move {
                    let id = claim.run.id.clone();
                    let result = run(shared, store, claim).await;
                    if let Err(error) = &result { eprintln!("scheduler {id}: {error:#}"); }
                    let _ = done.send((id, result.is_ok()));
                }));
            }
        }
        for worker in workers { let _ = worker.await; }
    })
}

fn next_loop_deadline(deadlines: Vec<(String, Option<i64>)>, checked_through: i64) -> Option<chrono::DateTime<chrono::Utc>> {
    deadlines.into_iter().filter_map(|(_, at)| at).filter(|at| *at > checked_through)
        .min().and_then(chrono::DateTime::from_timestamp_millis)
}

/// Raw loop timing hints. Eligibility is checked only when a loop is due, so an idle
/// scheduler tick does not decode and validate the whole catalog for every saved chat.
fn loop_deadlines(shared: &Shared) -> Result<Vec<(String, Option<i64>)>> {
    ConversationWriter::session_loop_deadlines(shared.library.root())
}

pub(super) async fn service_session_loops(shared: &Arc<Shared>, checked_through: i64) -> Result<()> {
    for (id, deadline) in loop_deadlines(shared)? {
        if deadline.is_some_and(|at| at > checked_through) {
            continue;
        }
        let _catalog = tokio::select! {
            biased;
            _ = shared.shutdown.cancelled() => break,
            _ = shared.admission_paused.cancelled() => break,
            guard = shared.catalog_edits.lock() => guard,
        };
        if !shared.library.session(&id).is_ok_and(|summary| session_loop::eligible(&summary)) {
            continue;
        }
        let Ok(session) = shared.session(&id).await else { continue; };
        if let Some(check) = shared.claim_goal_check(&session, checked_through)? {
            drop(_catalog);
            shared.verify_goal_check(&session, check).await?;
            continue;
        }
        let (occurrence, queued) = {
            let view = lock(&session.view);
            if !view.authority.allows_background() {
                continue;
            }
            let Some(state) = &view.authority.session_loop else { continue; };
            let queued = !view.running && state.active.as_ref().is_some_and(|active| {
                view.authority.receipts.iter().find(|receipt| receipt.status != "terminal")
                    .is_some_and(|head| head.status == "queued" && head.loop_occurrence.as_ref() == Some(active))
            });
            (state.due_for(&session, checked_through), queued)
        };
        if let Some(occurrence) = occurrence {
            // Capacity and provider errors leave the occurrence due for the next poll.
            let _ = shared.submit_loop(session, occurrence).await;
        } else if queued {
            drop(_catalog);
            shared.start_next(session)?;
        }
    }
    Ok(())
}

fn deadline_wait(
    store: &Store, checked_at: chrono::DateTime<chrono::Utc>, now: chrono::DateTime<chrono::Utc>,
) -> Option<Duration> {
    // Keep a deadline that passed after the last sweep. Already-inspected
    // overdue jobs retry on a poll, notification, or freed slot.
    store.next_due_after(checked_at).ok().flatten()
        .map(|at| (at - now).to_std().unwrap_or_default())
        .filter(|wait| *wait < Duration::from_secs(15))
}

fn claim_due(shared: &Shared, store: &Store, now: chrono::DateTime<chrono::Utc>) -> Vec<Claim> {
    let mut claims = match store.gateway_claims() { Ok(claims) => claims, Err(error) => { eprintln!("scheduler recovery: {error:#}"); vec![] } };
    let _admissions = lock(&shared.admissions);
    if shared.is_accepting_work() {
        // Script-only jobs never call a model, so a broken model setting must not stop them.
        let model_ready = shared.provider().validate().is_ok();
        let due = store.claim_due_matching(now, |job| model_ready || job.no_agent());
        match due { Ok(due) => claims.extend(due), Err(error) => eprintln!("scheduler claim: {error:#}") }
    }
    claims
}

async fn session_for(shared: &Arc<Shared>, store: &Store, claim: &Claim, workspace: &Path, route: &provider_catalog::Selection) -> Result<Arc<LiveSession>> {
    let _guard = shared.creates.lock().await;
    // Freeze the selection that passed prepare_job. The profile default may
    // already have changed while waiting for the session creation lock.
    let pinned = if claim.job.provider_pinned() {
        Some(route.admission_endpoint()?)
    } else {
        None
    };
    let id = if let Some(id) = &claim.run.gateway_session { id.clone() } else {
        let _admissions = lock(&shared.admissions);
        shared.require_admission().map_err(|error| anyhow::anyhow!(error.message))?;
        // A background chat: it never takes over the user's open "New chat" or the profile's
        // default project, and a retry after a crash finds the same chat by its run.
        let mut settings = Settings {
            source: "scheduled".into(), cwd: Some(workspace.to_owned()),
            model: Some(route.config.model.clone()), model_endpoint: pinned.clone(), ..Default::default()
        };
        if pinned.is_some() {
            settings.generation_options.provider_group.clone_from(&route.group);
        }
        let summary = shared.library.create_background_session(&format!("Run · {}", claim.job.title()), &format!("scheduled-run:{}", claim.run.id),
            |summary| settings.save(&summary.directory))?;
        store.bind_gateway_session(&claim.run.id, &summary.id)?;
        summary.id
    };
    let session = shared.session(&id).await.map_err(|error| anyhow::anyhow!(error.message))?;
    if let Some(expected) = pinned {
        let _admissions = lock(&shared.admissions);
        let mut settings = lock(&session.settings);
        let config = lock(&session.config);
        ensure!(settings.generation_options.provider_group == route.group
            && config.model == route.config.model
            && provider_catalog::ModelEndpoint::new(expected.id.clone(), &config)? == expected,
            "The scheduled provider changed after preparation");
        if let Some(saved) = &settings.model_endpoint {
            ensure!(saved == &expected, "The scheduled provider changed after preparation");
        } else {
            // Older gateways could bind the chat before saving a provider
            // endpoint. Only upgrade the untouched chat for this occurrence.
            let view = lock(&session.view);
            ensure!(settings.source == "scheduled"
                && settings.cwd.as_deref() == Some(workspace)
                && settings.model.as_ref() == Some(&route.config.model)
                && view.authority.receipts.is_empty()
                && view.history.turns.is_empty(),
                "Cannot recover the original scheduled chat");
            let mut upgraded = settings.clone();
            upgraded.model_endpoint = Some(expected);
            upgraded.save(&session.dir)?;
            *settings = upgraded;
        }
    }
    Ok(session)
}

fn prepare_workspace(store: &Store, claim: &Claim, config: &mut Config) -> Result<PathBuf> {
    let workspace = cron::prepare_job(store, claim, config)?;
    let workspace = workspace.canonicalize().context("Could not open the scheduled working directory")?;
    ensure!(workspace.is_dir(), "Scheduled working directory must be a folder");
    Ok(workspace)
}

struct SavedAdmission {
    receipt: Receipt,
    turn: Option<mercury_engine::Turn>,
}

fn saved_admission(shared: &Shared, claim: &Claim, submission: &str) -> Result<Option<SavedAdmission>> {
    let Some(id) = &claim.run.gateway_session else { return Ok(None); };
    let record = read_record(&shared.library.session_dir(id)?)?;
    Ok(record.authority.as_ref().and_then(|authority| {
        authority.receipts.iter().find(|receipt| receipt.input_id.as_deref() == Some(submission)).map(|receipt| {
            SavedAdmission {
                receipt: receipt.clone(),
                turn: receipt.turn_index.and_then(|index| record.history.turns.get(index).cloned()),
            }
        })
    }))
}

impl Shared {
    pub(super) fn drain_scheduler_pending(&self) -> Result<bool> {
        for claim in self.scheduler.gateway_claims()? {
            let submission = format!("cron:{}", claim.run.id);
            if saved_admission(self, &claim, &submission)?
                .is_some_and(|saved| matches!(saved.receipt.status.as_str(), "started" | "terminal"))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

fn fail_unadmitted(store: &Store, claim: &Claim, error: impl std::fmt::Display) -> Result<()> {
    let outcome = if store.cancellation_requested(&claim.run.id)? {
        Outcome::Cancelled { reason: "Stopped by the user".into() }
    } else {
        Outcome::Failed { error: error.to_string() }
    };
    store.finish(claim, outcome, chrono::Utc::now())
}

async fn wait_for_turn(shared: &Arc<Shared>, store: &Store, claim: &Claim, session: &Arc<LiveSession>, submission: &str) -> Result<Option<SavedAdmission>> {
    loop {
        if shared.shutdown.is_cancelled() { return Ok(None); }
        let cancellation_requested = store.cancellation_requested(&claim.run.id).unwrap_or(true);
        let (finished, cancelled_queued, deferred) = {
            let mut view = lock(&session.view);
            let index = view.authority.receipts.iter().position(|receipt| receipt.input_id.as_deref() == Some(submission))
                .context("Scheduled admission is missing")?;
            let receipt = &view.authority.receipts[index];
            // A completed run can share its chat with later user work. Its
            // cancellation flag must never reach that work's token.
            let mut cancelled_queued = false;
            if cancellation_requested && matches!(receipt.status.as_str(), "queued" | "parked") {
                let mut next = view.authority.clone();
                next.receipts[index].status = "terminal".into();
                next.receipts[index].outcome = Some("cancelled".into());
                next.persist(&session.writer, None)?;
                view.authority = next;
                view.revision += 1;
                cancelled_queued = true;
            } else if cancellation_requested && receipt.status == "started"
                && view.current_admission.as_deref() == Some(receipt.id.as_str())
            {
                if let Some(cancel) = &view.cancel { cancel.cancel(); }
            }
            let receipt = &view.authority.receipts[index];
            let finished = (receipt.status == "terminal").then(|| SavedAdmission {
                receipt: receipt.clone(),
                turn: receipt.turn_index.and_then(|index| view.history.turns.get(index).cloned()),
            });
            let deferred = !shared.is_accepting_work() && receipt.status != "started";
            (finished, cancelled_queued, deferred)
        };
        if cancelled_queued {
            shared.emit(session, "session.info", shared.info(session));
            shared.start_next(session.clone())?;
        }
        if finished.is_some() || deferred { return Ok(finished); }
        // Unknown external effects remain fenced until explicitly resolved.
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

pub(super) async fn routine_for(shared: &Arc<Shared>, job_id: &str, title: &str) -> Result<Arc<LiveSession>> {
    let _guard = shared.creates.lock().await;
    let path = shared.library.root().join("routine-chats.json");
    let mut index: BTreeMap<String, String> = match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
        Err(error) => return Err(error.into()),
    };
    let summary = match index.get(job_id).and_then(|id| shared.library.session(id).ok()).filter(|s| !s.archived) {
        Some(summary) => summary,
        None => {
            // Derive each successor from its predecessor so a retry finds the same replacement.
            let mut predecessor = index.get(job_id).cloned();
            let title = format!("Routine · {title}");
            let summary = loop {
                let key = match &predecessor {
                    Some(id) => format!("routine-chat:{job_id}:after:{id}"),
                    None => format!("routine-chat:{job_id}"),
                };
                let summary = shared.library.create_background_session(&title, &key, |_| Ok(()))?;
                if !summary.archived { break summary; }
                predecessor = Some(summary.id);
            };
            index.insert(job_id.to_owned(), summary.id.clone());
            let mut temp = NamedTempFile::new_in(shared.library.root())?;
            serde_json::to_writer_pretty(&mut temp, &index)?;
            temp.as_file().sync_all()?;
            temp.persist(&path)?;
            summary
        }
    };
    shared.session(&summary.id).await.map_err(|error| anyhow::anyhow!(error.message))
}

enum RoutinePublication {
    Deferred,
    Settled(Option<RunDelivery>),
    DeliveryHeld(&'static str),
}

fn delivery_checkpoint(route: &str, notification: messaging::RouteNotification) -> Result<RunDelivery> {
    let (status, intent_id) = match notification {
        messaging::RouteNotification::Queued { intent_id } => (DeliveryStatus::Queued, Some(intent_id)),
        messaging::RouteNotification::Held { intent_id } => (DeliveryStatus::Held, Some(intent_id)),
        messaging::RouteNotification::MissingRoute => (DeliveryStatus::MissingRoute, None),
        messaging::RouteNotification::NoOutput => anyhow::bail!("Scheduled publication has no saved output"),
    };
    Ok(RunDelivery { route: route.to_owned(), status, intent_id })
}

async fn publish_routine_turn(
    shared: &Arc<Shared>,
    store: &Store,
    claim: &Claim,
    turn: &mercury_engine::Turn,
    notification: Option<(&str, &str)>,
) -> Result<RoutinePublication> {
    let producer = ("cron", &claim.run.id);
    let source = format!("cron:{}", claim.run.id);
    loop {
        if shared.shutdown.is_cancelled() { return Ok(RoutinePublication::Deferred); }
        {
            // Select and publish together with respect to catalog archive and delete operations.
            let _catalog = shared.catalog_edits.lock().await;
            let routine = if let Some(id) = &claim.run.gateway_routine_session {
                match shared.session(id).await {
                    Ok(session) => session,
                    Err(error) if error.data["reason"] == "not_found" => {
                        let Some((route, _)) = notification else {
                            return Ok(RoutinePublication::Settled(None));
                        };
                        let Some(saved) = shared.messaging.existing_route_notification(route, &producer)? else {
                            return Ok(RoutinePublication::DeliveryHeld(
                                "The result remains in the run conversation. Channel delivery was held because the routine conversation is unavailable.",
                            ));
                        };
                        return Ok(RoutinePublication::Settled(Some(delivery_checkpoint(route, saved)?)));
                    }
                    Err(error) => anyhow::bail!(error.message),
                }
            } else {
                routine_for(shared, &claim.job.id, claim.job.title()).await?
            };
            let id = lock(&routine.summary).id.clone();
            if shared.try_publish_background_turn(&routine, &source, turn, || {
                // Save the chosen destination before writing the receipt so recovery follows it.
                if claim.run.gateway_routine_session.is_none() {
                    store.bind_gateway_routine(&claim.run.id, &id)?;
                }
                Ok(())
            })? {
                let delivery = if let Some((route, output)) = notification {
                    // Handoff uses this same lock. Once it wins, any existing
                    // outbox intent can drain but this run cannot create one.
                    let view = lock(&routine.view);
                    let sent = if view.authority.allows_background() {
                        Some(shared.messaging.notify_route(route, &producer, output.to_owned())?)
                    } else {
                        shared.messaging.existing_route_notification(route, &producer)?
                    };
                    let Some(sent) = sent else {
                        return Ok(RoutinePublication::DeliveryHeld(
                            "The routine result was saved. Channel delivery was held because the routine conversation changed ownership.",
                        ));
                    };
                    Some(delivery_checkpoint(route, sent)?)
                } else {
                    None
                };
                shared.emit(&routine, "session.info", shared.info(&routine));
                return Ok(RoutinePublication::Settled(delivery));
            }
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Whether the chat a run was bound to is gone from the catalog, as opposed to briefly unreadable.
fn chat_removed(shared: &Shared, id: &str) -> Result<bool> {
    if shared.library.session(id).is_ok() {
        return Ok(false);
    }
    Ok(!shared.library.authority_sessions()?.iter().any(|summary| summary.id == id))
}

/// Marks a cron run as owned by a live scheduler task for its whole
/// execution, so `cron.recover` never settles healthy in-flight work (a
/// script job begins before its chat binds and looks abandoned).
struct ActiveRunGuard {
    shared: Arc<Shared>,
    id: String,
}

impl ActiveRunGuard {
    fn register(shared: Arc<Shared>, id: String) -> Self {
        lock(&shared.active_cron_runs).insert(id.clone());
        Self { shared, id }
    }
}

impl Drop for ActiveRunGuard {
    fn drop(&mut self) {
        lock(&self.shared.active_cron_runs).remove(&self.id);
    }
}

async fn run(shared: Arc<Shared>, store: Store, claim: Claim) -> Result<()> {
    let _active = ActiveRunGuard::register(shared.clone(), claim.run.id.clone());
    if let Some(delivery) = claim.run.delivery.as_ref().filter(|delivery| delivery.status == DeliveryStatus::Pending) {
        if shared.shutdown.is_cancelled() { return Ok(()); }
        if delivery.route == "inbox" {
            store.publish_inbox_delivery(&claim.run.id, chrono::Utc::now())?;
            return Ok(());
        }
        let notification = shared.messaging.notify_route(
            &delivery.route,
            &("cron", &claim.run.id),
            claim.run.output.clone(),
        )?;
        let checkpoint = delivery_checkpoint(&delivery.route, notification)?;
        return store.record_gateway_delivery(&claim.run.id, checkpoint.status, checkpoint.intent_id);
    }

    let submission = format!("cron:{}", claim.run.id);
    // A run whose chat was deleted can neither be watched nor safely submitted again: it ends,
    // as stopped if the user asked for that, so it no longer holds a scheduler slot.
    if let Some(id) = &claim.run.gateway_session
        && chat_removed(&shared, id)?
    {
        let outcome = if store.cancellation_requested(&claim.run.id)? {
            Outcome::Cancelled { reason: "Stopped by the user".into() }
        } else {
            Outcome::Failed { error: "This run's chat was deleted, so how it ended is unknown".into() }
        };
        return store.finish(&claim, outcome, chrono::Utc::now());
    }
    // Once admitted, the durable receipt is authoritative even if the job or
    // provider configuration or working directory has changed before recovery.
    let saved = saved_admission(&shared, &claim, &submission)?;
    let finished = if saved.as_ref().is_some_and(|saved| saved.receipt.status == "terminal") {
        saved.expect("terminal admission")
    } else {
        let session = if saved.is_some() {
            // Opening a claimed admission may fail, but that is never permission
            // to resubmit or settle an uncertain external effect.
            shared.session(claim.run.gateway_session.as_deref().expect("saved session")).await
                .map_err(|error| anyhow::anyhow!(error.message))?
        } else {
            let outside_agent = cron::has_preflight(&claim.job);
            if outside_agent && claim.run.status != RunStatus::Claimed {
                if let Some(route) = claim.job.deliver.strip_prefix("channel:")
                    && let Some(output) = shared.messaging.notification_text(route, &("cron", &claim.run.id))?
                {
                    return store.finish_gateway_output(&claim, output, chrono::Utc::now());
                }
                // A started script can have effects without an agent receipt.
                // Preserve its run identity and never execute it again after recovery.
                fail_unadmitted(&store, &claim, "Mercury restarted while this job's script was running")?;
                return Ok(());
            }
            if store.cancellation_requested(&claim.run.id)? {
                store.finish(&claim, Outcome::Cancelled { reason: "Stopped by the user".into() }, chrono::Utc::now())?;
                return Ok(());
            }
            if !shared.is_accepting_work() { return Ok(()); }
            let mut prompt = claim.job.prompt.clone();
            if outside_agent {
                let started = {
                    let _admissions = lock(&shared.admissions);
                    if !shared.is_accepting_work() { return Ok(()); }
                    store.begin(&claim, chrono::Utc::now())
                };
                if let Err(error) = started {
                    fail_unadmitted(&store, &claim, format!("{error:#}"))?;
                    return Ok(());
                }
                match cron::preflight_with_cancel(&store, &claim, &shared.admission_paused).await {
                    Ok(cron::Preflight::Agent(text)) => prompt = text,
                    // The monitor's source is as it was: the run is recorded, and nothing is sent.
                    Ok(cron::Preflight::Unchanged) => {
                        store.finish(&claim, Outcome::Completed { output: "No change.".into() }, chrono::Utc::now())?;
                        return Ok(());
                    }
                    Ok(cron::Preflight::Done(output)) => {
                        return store.finish_gateway_output(&claim, output, chrono::Utc::now());
                    }
                    Err(error) => {
                        if !shared.is_accepting_work() { return Ok(()); }
                        fail_unadmitted(&store, &claim, format!("{error:#}"))?;
                        return Ok(());
                    }
                }
            }
            let mut route = shared.profile_model();
            let workspace = {
                let _admissions = lock(&shared.admissions);
                if !shared.is_accepting_work() { return Ok(()); }
                prepare_workspace(&store, &claim, &mut route.config)
            };
            let workspace = match workspace {
                Ok(workspace) => workspace,
                Err(error) => { fail_unadmitted(&store, &claim, format!("{error:#}"))?; return Ok(()); }
            };
            let session = match session_for(&shared, &store, &claim, &workspace, &route).await {
                Ok(session) => session,
                Err(_) if !shared.is_accepting_work() => return Ok(()),
                Err(error) => { fail_unadmitted(&store, &claim, format!("{error:#}"))?; return Ok(()); }
            };
            if claim.run.status == RunStatus::Claimed && !outside_agent {
                let started = {
                    let _admissions = lock(&shared.admissions);
                    if !shared.is_accepting_work() { return Ok(()); }
                    store.begin(&claim, chrono::Utc::now())
                };
                if let Err(error) = started {
                    fail_unadmitted(&store, &claim, format!("{error:#}"))?;
                    return Ok(());
                }
            }
            if let Err(error) = shared.submit_background(session.clone(), prompt, submission.clone(), !claim.run.manual, claim.job.provider_pinned().then_some(&route), None).await {
                if error.data["reason"] == "owner_draining" { return Ok(()); }
                // A failed directory sync can follow a successful atomic write.
                // Re-read the receipt before declaring that no work was admitted.
                let record = read_record(&session.dir)?;
                if record.authority.is_some_and(|authority| authority.receipts.iter().any(|receipt| receipt.input_id.as_deref() == Some(&submission))) {
                    return Err(anyhow::anyhow!(error.message));
                }
                fail_unadmitted(&store, &claim, error.message)?;
                return Ok(());
            }
            session
        };
        let Some(finished) = wait_for_turn(&shared, &store, &claim, &session, &submission).await? else {
            return Ok(());
        };
        finished
    };
    let turn = finished.turn;
    let mut outcome = match &turn {
        Some(turn) => match &turn.status {
            mercury_engine::Status::Complete => Outcome::Completed { output: cron::assistant_output(turn) },
            mercury_engine::Status::Interrupted => Outcome::Cancelled { reason: "Stopped by the user".into() },
            mercury_engine::Status::Failed(error) => Outcome::Failed { error: error.clone() },
            mercury_engine::Status::Running => Outcome::Failed { error: "Run ended without a terminal status".into() },
        },
        None if finished.receipt.outcome.as_deref() == Some("cancelled") => Outcome::Cancelled { reason: "Stopped by the user".into() },
        None => Outcome::Failed { error: "Run ended without a conversation turn".into() },
    };
    let notification = match &outcome {
        Outcome::Completed { output } if !output.trim().is_empty() => claim.job.deliver.strip_prefix("channel:")
            .filter(|route| !route.is_empty()).map(|route| (route, output.as_str())),
        _ => None,
    };
    let delivery = if let Some(turn) = &turn {
        match publish_routine_turn(&shared, &store, &claim, turn, notification).await {
            Ok(RoutinePublication::Settled(delivery)) => delivery,
            Ok(RoutinePublication::Deferred) => return Ok(()),
            Ok(RoutinePublication::DeliveryHeld(reason)) => {
                outcome = Outcome::Failed { error: reason.into() };
                None
            }
            Err(error) if error.is::<crate::peer_routes::BackgroundRouteChanged>() => {
                outcome = Outcome::Failed {
                    error: "The routine conversation changed ownership before the result could be published".into(),
                };
                None
            }
            Err(error) => return Err(error),
        }
    } else {
        None
    };
    let now = chrono::Utc::now();
    match (outcome, delivery) {
        (Outcome::Completed { output }, Some(delivery)) => {
            store.finish_gateway_publication(&claim, output, delivery, now)
        }
        (Outcome::Completed { output }, None) if claim.job.delivers_to_inbox() && !output.trim().is_empty() => {
            store.finish_gateway_inbox(&claim, output, now).map(|_| ())
        }
        (outcome, _) => store.finish(&claim, outcome, now),
    }
}

/// What a boot-time stuck-run scan settled and deliberately left alone.
pub(super) struct StuckRecovery {
    pub scanned: usize,
    pub settled: Vec<String>,
    pub skipped_uncertain: Vec<String>,
    pub skipped_active: Vec<String>,
}

/// Settle Running gateway runs whose chat is missing or deleted, for `cron.recover`.
/// A run with a non-terminal saved admission is uncertain in exactly the sense `run`
/// refuses to resubmit or settle it, so it is skipped untouched; a run whose chat is
/// still present is left for the scheduler loop, which owns its admission.
pub(super) fn recover_stuck_runs(shared: &Shared, store: &Store) -> Result<StuckRecovery> {
    let mut recovery = StuckRecovery { scanned: 0, settled: Vec::new(), skipped_uncertain: Vec::new(), skipped_active: Vec::new() };
    for claim in store.gateway_claims()? {
        if claim.run.status != RunStatus::Running {
            continue;
        }
        // Owned by a live scheduler task in this process (e.g. a script job
        // in preflight before its chat binds): healthy work, not abandoned.
        if lock(&shared.active_cron_runs).contains(&claim.run.id) {
            recovery.scanned += 1;
            recovery.skipped_active.push(claim.run.id.clone());
            continue;
        }
        recovery.scanned += 1;
        let submission = format!("cron:{}", claim.run.id);
        // Deleted-chat first, as in `run`: its saved admission can no longer be read.
        let dead = match &claim.run.gateway_session {
            None => true,
            Some(id) => match chat_removed(shared, id) {
                Ok(true) => true,
                Ok(false) => match saved_admission(shared, &claim, &submission) {
                    Ok(Some(saved)) if saved.receipt.status != "terminal" => {
                        recovery.skipped_uncertain.push(claim.run.id.clone());
                        continue;
                    }
                    Ok(_) => false,
                    Err(_) => {
                        recovery.skipped_uncertain.push(claim.run.id.clone());
                        continue;
                    }
                },
                Err(_) => {
                    recovery.skipped_uncertain.push(claim.run.id.clone());
                    continue;
                }
            },
        };
        if !dead {
            continue;
        }
        let error = if claim.run.gateway_session.is_none() {
            "Gateway restarted before this run's chat was bound; how it ended is unknown"
        } else {
            "This run's chat was deleted, so how it ended is unknown"
        };
        let outcome = if store.cancellation_requested(&claim.run.id)? {
            Outcome::Cancelled { reason: "Stopped by the user".into() }
        } else {
            Outcome::Failed { error: error.into() }
        };
        store.finish(&claim, outcome, chrono::Utc::now())?;
        recovery.settled.push(claim.run.id.clone());
    }
    Ok(recovery)
}

/// The local management surface accepts exact IDs. Never fall back to a
/// similarly named job, or expose script paths and destination credentials.
fn public_job_row(job: &cron::Job) -> Value {
    json!({"id":job.id,"job_id":job.id,"name":job.name,"prompt":job.prompt,"schedule":job.draft().schedule,
        "timezone":job.timezone(),"enabled":job.enabled,"state":job.state,"repeat":job.repeat.times,
        "last_run_at":job.last_run_at,"last_status":job.last_status,"next_run_at":job.next_run_at,
        "import_review_pending":job.import_review_pending()})
}

fn find(store: &cron::Store, id: &str) -> Result<cron::Job, RpcError> {
    store
        .jobs()
        .map_err(RpcError::internal)?
        .into_iter()
        .find(|job| job.id == id)
        .ok_or_else(|| RpcError::new(4004, "not_found", "Scheduled job not found"))
}

pub(super) async fn public_jobs(shared: Arc<Shared>, id: Option<String>) -> RpcResult {
    tokio::task::spawn_blocking(move || {
        if let Some(id) = id {
            let job = find(&shared.scheduler, &id)?;
            return Ok(public_job_row(&job));
        }
        let jobs = shared.scheduler.jobs().map_err(RpcError::internal)?;
        Ok(json!({"jobs":jobs.iter().map(public_job_row).collect::<Vec<_>>(),"count":jobs.len()}))
    })
    .await
    .map_err(RpcError::internal)?
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PublicJobDraft {
    #[serde(default)]
    name: String,
    prompt: String,
    schedule: String,
    timezone: Option<String>,
    repeat: Option<u32>,
    #[serde(default)]
    paused: bool,
}

pub(super) enum JobOperation {
    Create(PublicJobDraft),
    CreateInbox { key: String, name: String, prompt: String, schedule: String },
    Pause(String),
    Resume(String),
    Remove(String),
    Trigger(String, String),
}

fn apply_public_job(shared: &Shared, operation: JobOperation) -> RpcResult {
    let store = &shared.scheduler;
    let now = chrono::Utc::now();
    let refused = |error: anyhow::Error| RpcError::new(4001, "job_conflict", error.to_string());
    let id = match operation {
        JobOperation::Create(draft) => {
            let new = cron::Draft {
                name: draft.name,
                prompt: draft.prompt,
                schedule: draft.schedule,
                timezone: draft.timezone.unwrap_or_else(|| "UTC".into()),
                repeat: draft.repeat,
                paused: draft.paused,
                ..Default::default()
            };
            let job = store
                .create(new, now)
                .map_err(|error| RpcError::invalid(error.to_string()))?;
            return Ok(public_job_row(&job));
        }
        JobOperation::CreateInbox { key, name, prompt, schedule } => {
            let id = store.create_inbox_routine(&key, name, prompt, schedule, now)
                .map_err(|error| {
                    if error.is::<cron::DraftConflict>() || error.is::<cron::DraftExpired>() {
                        refused(error)
                    } else {
                        RpcError::invalid("Could not save the Inbox routine. Check the schedule, prompt and request ID.")
                    }
                })?;
            return Ok(json!({"job_id":id,"deliver":"inbox"}));
        }
        JobOperation::Pause(id) => {
            find(store, &id)?;
            store.pause(&id, now).map_err(refused)?;
            id
        }
        JobOperation::Resume(id) => {
            find(store, &id)?;
            store.resume(&id, now).map_err(refused)?;
            id
        }
        JobOperation::Remove(id) => {
            find(store, &id)?;
            store.remove(&id).map_err(refused)?;
            return Ok(json!({"job_id":id,"deleted":true}));
        }
        JobOperation::Trigger(id, key) => {
            find(store, &id)?;
            let _admission = lock(&shared.admissions);
            shared.require_admission()?;
            let claim = store.claim_gateway_now(&id, &key, now).map_err(refused)?;
            return Ok(json!({"job_id":id,"run_id":claim.run.id,"status":claim.run.status}));
        }
    };
    Ok(public_job_row(&find(store, &id)?))
}

pub(super) async fn change_job(shared: Arc<Shared>, op: JobOperation) -> RpcResult {
    let permit = shared.admit_operation()?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let value = apply_public_job(&shared, op)?;
        shared.scheduler_notify.notify_one();
        Ok(value)
    })
    .await
    .map_err(RpcError::internal)?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_loop_deadline_crossed_after_a_scan_remains_visible() {
        let deadlines = vec![("inspected".to_owned(), Some(100)), ("newly due".to_owned(), Some(101))];
        assert_eq!(next_loop_deadline(deadlines.clone(), 100).unwrap().timestamp_millis(), 101);
        assert!(next_loop_deadline(deadlines, 101).is_none());
    }

    #[tokio::test]
    async fn loop_discovery_does_not_decode_the_whole_catalog() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("agent-settings.json"), r#"{"memory_provider":"off"}"#).unwrap();
        let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
        let mut gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        if let Some(task) = gateway.scheduler_task.take() {
            task.abort();
            let _ = task.await;
        }
        let shared = gateway.shared.clone();
        let looped = shared.library.create_session(None, Some("Looped")).unwrap();
        let unrelated = shared.library.create_session(None, Some("Unrelated")).unwrap();
        let session = shared.session(&looped.id).await.unwrap();
        shared.control_session_loop(
            session,
            session_loop::LoopCommand::Start(session_loop::LoopSpec {
                prompt: "check".into(),
                interval_ms: Some(60_000),
                run_limit: None,
                pause_at_limit: false,
                until: None,
                later: false,
                goal: false,
            }),
            None,
            None,
        ).await.unwrap();
        assert_eq!(loop_deadlines(&shared).unwrap().len(), 1);

        let db = mercury_engine::db::open(shared.library.root()).unwrap();
        let original: String = db.query_row(
            "SELECT body FROM records WHERE document = 'catalog' AND kind = 'session' AND id = ?1",
            [unrelated.id.as_str()],
            |row| row.get(0),
        ).unwrap();
        db.execute(
            "UPDATE records SET body = '{' WHERE document = 'catalog' AND kind = 'session' AND id = ?1",
            [unrelated.id.as_str()],
        ).unwrap();
        assert!(shared.library.authority_sessions().is_err(), "the damaged record breaks a full catalog read");
        assert_eq!(loop_deadlines(&shared).unwrap().len(), 1, "loop timing does not depend on unrelated catalog rows");
        db.execute(
            "UPDATE records SET body = ?1 WHERE document = 'catalog' AND kind = 'session' AND id = ?2",
            rusqlite::params![original, unrelated.id],
        ).unwrap();
        drop(db);
        drop(shared);
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn archived_and_group_loops_stay_idle() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("agent-settings.json"), r#"{"memory_provider":"off"}"#).unwrap();
        let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
        let mut gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        if let Some(task) = gateway.scheduler_task.take() {
            task.abort();
            let _ = task.await;
        }
        let shared = gateway.shared.clone();
        let now = chrono::Utc::now().timestamp_millis();
        let archived = shared.library.create_session(None, Some("Archived")).unwrap();
        let session = shared.session(&archived.id).await.unwrap();
        shared.control_session_loop(
            session,
            session_loop::LoopCommand::Start(session_loop::LoopSpec {
                prompt: "check".into(),
                interval_ms: Some(60_000),
                run_limit: None,
                pause_at_limit: false,
                until: None,
                later: false,
                goal: false,
            }),
            None,
            None,
        ).await.unwrap();
        shared.library.set_archived(&archived.id, true).unwrap();

        let ada = shared.library.create_bot("Ada", "", "", "").unwrap();
        let grace = shared.library.create_bot("Grace", "", "", "").unwrap();
        let group = shared.library.create_group("Review", &[ada.name, grace.name]).unwrap();
        let chat = shared.library.group_chat(&group.id).unwrap();
        let group_session = shared.session(&chat.id).await.unwrap();
        let state: session_loop::LoopState = serde_json::from_value(json!({
            "id": "group-loop",
            "prompt": "check",
            "interval_ms": 60_000,
            "run_limit": null,
            "pause_at_limit": false,
            "until": null,
            "later": false,
            "status": "running",
            "next_due_ms": now - 1,
            "active": null,
            "ordinal": 0,
            "runs": 0,
            "window_start": 0,
            "delay_ms": 60_000
        })).unwrap();
        {
            let mut view = lock(&group_session.view);
            view.authority.session_loop = Some(state);
            view.authority.persist(&group_session.writer, None).unwrap();
        }

        service_session_loops(&shared, now + 1_000_000).await.unwrap();
        assert!(lock(&group_session.view).authority.receipts.is_empty());
        let archived_session = shared.session(&archived.id).await.unwrap();
        assert!(lock(&archived_session.view).authority.receipts.is_empty());
        drop(archived_session);
        drop(group_session);
        drop(shared);
        gateway.shutdown().await.unwrap();
    }
    use axum::{Json, Router, body::{Body, Bytes}, http::header, response::{IntoResponse, Response}, routing::post};
    use futures_util::{stream, StreamExt};
    use std::convert::Infallible;
    use tokio::{net::TcpListener, time::timeout};

    async fn model(Json(request): Json<Value>) -> Response {
        let last = request["messages"].as_array().unwrap().last().unwrap();
        if last["content"] == "slow" {
            let chunk = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Waiting\"},\"finish_reason\":null}]}\n\n";
            let body = stream::once(async move { Ok::<_, Infallible>(Bytes::from(chunk)) }).chain(stream::pending());
            return ([(header::CONTENT_TYPE, "text/event-stream")], Body::from_stream(body)).into_response();
        }
        let content = if last["content"] == "quiet" { "`[SILENT]`" } else { "done" };
        let chunk = json!({"choices":[{"index":0,"delta":{"content":content},"finish_reason":"stop"}]});
        ([(header::CONTENT_TYPE, "text/event-stream")], format!("data: {chunk}\n\n")).into_response()
    }

    #[test]
    fn a_deadline_crossed_after_a_sweep_wakes_immediately() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_view(dir.path()).unwrap();
        let checked_at = chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        store.create(cron::Draft {
            prompt: "check".into(),
            schedule: "* * * * * *".into(),
            ..Default::default()
        }, checked_at).unwrap();

        let now = checked_at + chrono::Duration::seconds(1);
        assert_eq!(deadline_wait(&store, checked_at, now), Some(Duration::ZERO));
        assert_eq!(deadline_wait(&store, now, now), None);
    }

    #[tokio::test]
    async fn a_seconds_schedule_runs_twice_before_the_next_poll() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("scripts")).unwrap();
        // Each run outlasts the one-second interval, so the next occurrence comes due while it is live.
        fs::write(dir.path().join("scripts/tick.py"), "import time\ntime.sleep(1.5)\nprint('tick')").unwrap();
        let store = Store::open_view(dir.path()).unwrap();
        let job = store.create(cron::Draft {
            script: "tick.py".into(), no_agent: true, repeat: Some(2),
            schedule: "* * * * * *".into(), ..Default::default()
        }, chrono::Utc::now()).unwrap();
        let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        let admitted = timeout(Duration::from_secs(13), async {
            loop {
                if store.runs(&job.id).unwrap().len() == 2 { break; }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }).await;
        let completed = if admitted.is_ok() {
            timeout(Duration::from_secs(15), async {
                loop {
                    if store.runs(&job.id).unwrap().iter().all(|run| !run.status.live()) { break; }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }).await.is_ok()
        } else {
            false
        };
        let runs = store.runs(&job.id).unwrap();
        gateway.shutdown().await.unwrap();
        assert!(admitted.is_ok(), "both occurrences must be admitted before the 15-second recovery poll: {runs:?}");
        assert!(completed && runs.iter().all(|run| run.status == RunStatus::Completed), "both scripts must complete: {runs:?}");
    }

    #[tokio::test]
    async fn a_claimed_run_stays_recoverable_when_admission_pauses() {
        let dir = tempfile::tempdir().unwrap();
        let (gateway, server) = isolated_gateway(dir.path()).await;
        let store = &gateway.shared.scheduler;
        let now = chrono::Utc::now();
        let job = store.create(cron::Draft {
            prompt: "scheduled".into(),
            paused: true,
            ..Default::default()
        }, now).unwrap();
        let claim = store.claim_gateway_now(&job.id, "manual", now).unwrap();
        gateway.shared.admission_paused.cancel();

        run(gateway.shared.clone(), store.clone(), claim).await.unwrap();

        let runs = store.gateway_claims().unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].run.status, RunStatus::Claimed);
        assert!(runs[0].run.gateway_session.is_none());
        assert!(!gateway.shared.drain_scheduler_pending().unwrap());
        gateway.shutdown().await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn a_run_whose_chat_was_deleted_ends_and_frees_its_slot() {
        let dir = tempfile::tempdir().unwrap();
        let (gateway, server) = isolated_gateway(dir.path()).await;
        let store = &gateway.shared.scheduler;
        let now = chrono::Utc::now();
        let job = store.create(cron::Draft { prompt: "reminder".into(), paused: true, ..Default::default() }, now).unwrap();
        let claim = store.claim_gateway_now(&job.id, "manual", now).unwrap();
        let chat = gateway.shared.library.create_background_session("Run chat", "sample", |_| Ok(())).unwrap();
        store.bind_gateway_session(&claim.run.id, &chat.id).unwrap();
        store.begin(&claim, now).unwrap();
        gateway.shared.library.set_session_flags(&chat.id, Some(true), None).unwrap();
        gateway.shared.library.delete_archived(&chat.id).unwrap();
        store.cancel(&claim.run.id).unwrap();
        let recovered = store.gateway_claims().unwrap().pop().unwrap();
        run(gateway.shared.clone(), store.clone(), recovered).await.unwrap();
        assert!(store.gateway_claims().unwrap().is_empty());
        assert_eq!(store.runs(&job.id).unwrap()[0].status, RunStatus::Cancelled);
        server.abort();
    }

    async fn isolated_gateway(root: &Path) -> (RunningGateway, JoinHandle<()>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, Router::new().route("/v1/chat/completions", post(model))).await.unwrap();
        });
        let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: base, model: "fixture".into(), api_key: String::new() };
        let mut gateway = Gateway::start(GatewayConfig::new(root, config)).await.unwrap();
        let scheduler = gateway.scheduler_task.take().unwrap();
        scheduler.abort();
        let _ = scheduler.await;
        (gateway, server)
    }

    async fn bound_claim(gateway: &RunningGateway) -> (Claim, Arc<LiveSession>) {
        bound_claim_for(gateway, cron::Draft { prompt: "scheduled".into(), paused: true, ..Default::default() }).await
    }

    async fn bound_claim_for(gateway: &RunningGateway, draft: cron::Draft) -> (Claim, Arc<LiveSession>) {
        let store = &gateway.shared.scheduler;
        let job = store.create(draft, chrono::Utc::now()).unwrap();
        let claim = store.claim_gateway_now(&job.id, "manual", chrono::Utc::now()).unwrap();
        let mut route = gateway.shared.profile_model();
        let workspace = prepare_workspace(store, &claim, &mut route.config).unwrap();
        let session = session_for(&gateway.shared, store, &claim, &workspace, &route).await.unwrap();
        store.begin(&claim, chrono::Utc::now()).unwrap();
        let claim = store.gateway_claims().unwrap().into_iter().find(|saved| saved.run.id == claim.run.id).unwrap();
        (claim, session)
    }

    #[tokio::test]
    async fn a_legacy_pinned_chat_is_bound_only_before_admission_on_the_original_route() {
        for case in ["unchanged", "provider", "model", "source", "workspace", "missing model", "admitted"] {
            let dir = tempfile::tempdir().unwrap();
            let (gateway, server) = isolated_gateway(dir.path()).await;
            let shared = &gateway.shared;
            let store = &shared.scheduler;
            let route = shared.profile_model();
            let now = chrono::Utc::now();
            let job = store.create(cron::Draft {
                provider: Some(route.config.base_url.clone()), model: Some(route.config.model.clone()),
                prompt: "scheduled".into(), paused: true, ..Default::default()
            }, now).unwrap();
            let claim = store.claim_gateway_now(&job.id, "manual", now).unwrap();
            let workspace = prepare_workspace(store, &claim, &mut route.config.clone()).unwrap();
            let settings = Settings {
                source: if case == "source" { "desktop" } else { "scheduled" }.into(),
                cwd: Some(if case == "workspace" { dir.path().to_owned() } else { workspace }),
                model: match case {
                    "model" => Some("different".into()),
                    "missing model" => None,
                    _ => Some(route.config.model.clone()),
                },
                ..Default::default()
            };
            let chat = shared.library.create_background_session("Run", &format!("scheduled-run:{}", claim.run.id),
                |summary| settings.save(&summary.directory)).unwrap();
            store.bind_gateway_session(&claim.run.id, &chat.id).unwrap();
            let replacement = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            if case == "admitted" {
                store.begin(&claim, now).unwrap();
                let session = shared.session(&chat.id).await.unwrap();
                let submission = format!("cron:{}", claim.run.id);
                shared.submit_background(session.clone(), job.prompt.clone(), submission.clone(), false, None, None).await.unwrap();
                wait_for_receipt(shared, &session, &submission, "terminal").await;
            }
            if matches!(case, "provider" | "admitted") {
                lock(&shared.provider).config.base_url = format!("http://{}/v1", replacement.local_addr().unwrap());
            }
            let recovered = store.gateway_claims().unwrap().pop().unwrap();
            run(shared.clone(), store.clone(), recovered).await.unwrap();
            let saved = Settings::read(&chat.directory).unwrap();
            let result = &store.runs(&job.id).unwrap()[0];
            assert_eq!(result.status, if matches!(case, "unchanged" | "admitted") {
                RunStatus::Completed
            } else { RunStatus::Failed }, "{case}");
            assert_eq!(saved.model_endpoint.is_some(), case == "unchanged", "{case}");
            if case == "unchanged" {
                assert!(saved.model_endpoint == Some(provider_catalog::ModelEndpoint::new(None, &route.config).unwrap()));
            }
            let record = read_record(&chat.directory).unwrap();
            let count = usize::from(matches!(case, "unchanged" | "admitted"));
            assert_eq!(record.history.turns.len(), count, "{case}");
            assert_eq!(record.authority.map_or(0, |a| a.receipts.len()), count, "{case}");
            assert!(timeout(Duration::from_millis(50), replacement.accept()).await.is_err());
            server.abort();
        }
    }

    #[tokio::test]
    async fn a_prepared_pinned_job_never_submits_to_a_replacement_default() {
        for change in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (gateway, server) = isolated_gateway(dir.path()).await;
            let store = &gateway.shared.scheduler;
            let replacement = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let mut route = gateway.shared.profile_model();
            let now = chrono::Utc::now();
            let job = store.create(cron::Draft {
                provider: Some(route.config.base_url.clone()),
                model: Some(route.config.model.clone()),
                prompt: "Reviewed routine".into(), paused: true, ..Default::default()
            }, now).unwrap();
            let claim = store.claim_gateway_now(&job.id, "manual", now).unwrap();
            let workspace = prepare_workspace(store, &claim, &mut route.config).unwrap();
            if change {
                lock(&gateway.shared.provider).config.base_url = format!("http://{}/v1", replacement.local_addr().unwrap());
            }
            let result = session_for(&gateway.shared, store, &claim, &workspace, &route).await;
            if change {
                assert!(result.is_err());
            } else {
                let session = result.unwrap();
                assert_eq!(lock(&session.config).base_url, route.config.base_url);
                assert!(lock(&session.settings).model_endpoint.is_some());
                gateway.shared.submit_background(session, job.prompt.clone(), claim.run.id.clone(), false, Some(&route), None).await.unwrap();
            }
            assert!(timeout(Duration::from_millis(100), replacement.accept()).await.is_err());
            server.abort();
        }
    }

    #[tokio::test]
    async fn a_pinned_admission_rejects_a_changed_route_but_replays_its_existing_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let (gateway, server) = isolated_gateway(dir.path()).await;
        let shared = &gateway.shared;
        let route = shared.profile_model();
        let (claim, session) = bound_claim_for(&gateway, cron::Draft {
            provider: Some(route.config.base_url.clone()),
            model: Some(route.config.model.clone()),
            prompt: "scheduled".into(),
            paused: true,
            ..Default::default()
        }).await;
        let submission = format!("cron:{}", claim.run.id);
        for change in ["model", "endpoint", "credential", "group"] {
            {
                let _admissions = lock(&shared.admissions);
                let mut settings = lock(&session.settings);
                let mut config = lock(&session.config);
                match change {
                    "model" => config.model = "alternate".into(),
                    "endpoint" => settings.model_endpoint = None,
                    "credential" => config.api_key = "replacement".into(),
                    "group" => settings.generation_options.provider_group = Some("alternate".into()),
                    _ => unreachable!(),
                }
            }
            let error = shared.submit_background(
                session.clone(), "scheduled".into(), submission.clone(), false, Some(&route),
                None,
            ).await.unwrap_err();
            assert_eq!(error.data["reason"], "provider_changed", "{change}");
            assert!(lock(&session.view).authority.receipts.is_empty(), "{change}");
            {
                let _admissions = lock(&shared.admissions);
                let mut settings = lock(&session.settings);
                let mut config = lock(&session.config);
                config.model.clone_from(&route.config.model);
                config.api_key.clone_from(&route.config.api_key);
                settings.model_endpoint = Some(route.admission_endpoint().unwrap());
                settings.generation_options.provider_group.clone_from(&route.group);
            }
        }
        let admitted = shared.submit_background(
            session.clone(), "scheduled".into(), submission.clone(), false, Some(&route),
            None,
        ).await.unwrap();
        wait_for_receipt(shared, &session, &submission, "terminal").await;
        {
            let _admissions = lock(&shared.admissions);
            lock(&session.config).model = "alternate".into();
        }
        let replay = shared.submit_background(
            session.clone(), "scheduled".into(), submission, false, Some(&route),
            None,
        ).await.unwrap();
        assert_eq!(admitted["admission_id"], replay["admission_id"]);
        {
            let view = lock(&session.view);
            assert_eq!(view.authority.receipts.len(), 1);
            assert_eq!(view.authority.receipts[0].model, route.config.model);
        }
        gateway.shutdown().await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn browser_inbox_routine_runs_once_and_keeps_both_chats_across_replay() {
        let dir = tempfile::tempdir().unwrap();
        let (gateway, server) = isolated_gateway(dir.path()).await;
        let shared = &gateway.shared;
        let store = &shared.scheduler;
        let now = chrono::Utc::now();
        let ms = now.timestamp_millis();
        let create = || JobOperation::CreateInbox {
            key: format!("{:08x}-{:04x}-7000-8000-000000000001", ms >> 16, ms & 0xffff),
            name: "Report".into(), prompt: "scheduled".into(), schedule: "in 1m".into(),
        };
        let saved = change_job(shared.clone(), create()).await.unwrap();
        let mut due = store.claim_due(now + chrono::Duration::minutes(2)).unwrap();
        assert_eq!(due.len(), 1);
        let claim = due.pop().unwrap();
        assert_eq!(saved["job_id"], claim.job.id);
        let id = claim.run.id.clone();
        run(shared.clone(), store.clone(), claim).await.unwrap();
        assert_eq!(change_job(shared.clone(), create()).await.unwrap(), saved);
        assert!(store.claim_due(now + chrono::Duration::minutes(5)).unwrap().is_empty());
        let (items, unread) = store.inbox_items(50).unwrap();
        assert_eq!((items.len(), unread), (1, 1));
        let item = &items[0];
        assert_eq!(item.run_id, id);
        assert_eq!(item.output, "done");
        assert_ne!(item.session_id, item.routine_session_id);
        for chat in [&item.session_id, &item.routine_session_id] {
            assert!(shared.library.session(chat.as_ref().unwrap()).is_ok());
        }
        store.set_inbox_read(&item.id, true, chrono::Utc::now()).unwrap().unwrap();
        let reopened = Store::open_view(dir.path()).unwrap();
        let (items, unread) = reopened.inbox_items(50).unwrap();
        assert_eq!((reopened.jobs().unwrap().len(), items.len(), unread), (1, 1, 0));
        assert_eq!(items[0].run_id, id);
        server.abort();
    }

    #[tokio::test]
    async fn a_scheduled_run_keeps_its_own_folder_and_leaves_the_users_new_chat_alone() {
        let dir = tempfile::tempdir().unwrap();
        let (project, job_folder) = (dir.path().join("project-a"), dir.path().join("job-b"));
        fs::create_dir(&project).unwrap();
        fs::create_dir(&job_folder).unwrap();
        fs::write(dir.path().join("agent-settings.json"), serde_json::json!({"default_directory": project}).to_string()).unwrap();
        let library = Library::open(dir.path()).unwrap();
        let blank = library.create_session(None, None).unwrap();
        let (gateway, server) = isolated_gateway(dir.path()).await;
        let (claim, session) = bound_claim_for(&gateway, cron::Draft {
            prompt: "scheduled".into(), workdir: Some(job_folder.clone()), paused: true, ..Default::default()
        }).await;
        let run_chat = claim.run.gateway_session.clone().unwrap();
        assert_ne!(run_chat, blank.id, "the run has a chat of its own");
        assert_eq!(library.active_session().unwrap().map(|s| s.id), Some(blank.id.clone()), "the user's selection is unchanged");
        assert_eq!(library.session(&blank.id).unwrap().title, "New chat");
        assert_eq!(library.session(&run_chat).unwrap().project_id, None, "not filed under the default project");
        assert_eq!(gateway.shared.library.workspace_for_session(&run_chat).unwrap(), None);
        assert_eq!(session.settings.lock().unwrap().cwd.as_deref(), Some(job_folder.canonicalize().unwrap().as_path()));
        server.abort();
    }

    #[test]
    fn a_completion_records_silence_and_a_human_steer() {
        let mut payload = json!({"text":"","status":"complete"});
        mark_delivery(&mut payload, true, false);
        assert_eq!(payload["silenced"], true);
        assert_eq!(payload["interactive"], Value::Null);
        let mut payload = json!({"text":"[SILENT]","status":"complete"});
        mark_delivery(&mut payload, false, true);
        assert_eq!(payload["interactive"], true, "a replay quotes the steered reply");
        assert_eq!(payload["silenced"], Value::Null);
        let mut payload = json!({"text":"done","status":"complete"});
        mark_delivery(&mut payload, false, false);
        assert_eq!(payload, json!({"text":"done","status":"complete"}), "an ordinary delivery adds nothing");
    }

    #[tokio::test]
    async fn a_restricted_turn_keeps_its_held_reply_off_the_wire() {
        let dir = tempfile::tempdir().unwrap();
        let (gateway, server) = isolated_gateway(dir.path()).await;
        let id = gateway.shared.library.create_session(None, None).unwrap().id;
        let session = gateway.shared.session(&id).await.unwrap();
        let mut stream = TurnStream {
            first_tool_feedback: None, unattended: false, silence_eligible: true,
            hold: ReplyHold::for_turn(true), approval_context: None, id: "turn".into(),
            identity: EffectIdentity {
                profile: gateway.shared.profile_id.clone(), session: id.clone(), workspace: None,
                actor: EffectActor::operator(None), execution_generation: 0, route_generation: Some(1),
            },
            segment: 0, offset: 0, sealed: Default::default(), tools: Default::default(), results: Default::default(),
        };
        assert_eq!(stream.hold.chunk("A streamed reply."), None, "the reply is held first");
        let deltas = |session: &Arc<LiveSession>| {
            let view = lock(&session.view);
            view.replay_after(0).filter(|event| event["type"] == "message.delta")
                .map(|event| event["payload"]["text"].as_str().unwrap_or_default().to_owned())
                .collect::<Vec<_>>()
        };
        gateway.shared.settle_finish(&session, &mut stream, true);
        assert!(deltas(&session).is_empty(), "a restricted turn broadcasts nothing");
        gateway.shared.settle_finish(&session, &mut stream, false);
        assert_eq!(deltas(&session), ["A streamed reply."], "the ordinary turn gets its answer once");
        gateway.shutdown().await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn a_quiet_agent_run_keeps_its_transcript_and_skips_channel_delivery() {
        let dir = tempfile::tempdir().unwrap();
        let (gateway, server) = isolated_gateway(dir.path()).await;
        let store = &gateway.shared.scheduler;
        let mut quiet_chat = None;
        let mut normal_chat = None;
        for (prompt, expected) in [("quiet", ""), ("scheduled", "done")] {
            let job = store.create(cron::Draft {
                prompt: prompt.into(), deliver: format!("channel:route-{}", "a".repeat(64)), paused: true,
                ..Default::default()
            }, chrono::Utc::now()).unwrap();
            let claim = store.claim_gateway_now(&job.id, prompt, chrono::Utc::now()).unwrap();
            run(gateway.shared.clone(), store.clone(), claim).await.unwrap();
            let result = store.runs(&job.id).unwrap().pop().unwrap();
            assert_eq!(result.status, RunStatus::Completed);
            assert_eq!(result.output, expected);
            let chat = result.gateway_session.clone().unwrap();
            let session = gateway.shared.session(&chat).await.unwrap();
            if expected.is_empty() {
                assert!(result.delivery.is_none());
                let run_dir = gateway.shared.library.session_dir(&chat).unwrap();
                let record = read_record(&run_dir).unwrap();
                assert!(record.history.turns[0].entries.iter().any(|entry| {
                    matches!(entry, mercury_engine::Entry::Assistant { text, .. } if text == "`[SILENT]`")
                }), "the audit record keeps the marker");
                let view = lock(&session.view);
                // The receipt is what a restart or a settlement retry replays: no reply text,
                // and the silence verdict travels with it.
                let receipt = view.authority.receipts.iter()
                    .find(|receipt| receipt.input_id.as_deref() == Some(format!("cron:{}", result.id).as_str()))
                    .expect("the run's admission");
                assert_eq!(receipt.result.as_ref().unwrap()["text"], "");
                assert_eq!(receipt.result.as_ref().unwrap()["silenced"], true);
                // The viewer's transcript keeps the row's identity and turn status but withholds
                // the marker; a second read (a reconnect) projects the same rows.
                let rows = transcript(&chat, &view.history, Some(&view.authority));
                assert_eq!(rows.len(), 2, "{rows:?}");
                let marker = &rows[1];
                assert_eq!(marker["role"], "assistant");
                assert_eq!(marker["display_kind"], "hidden");
                assert_eq!(marker["text"], "");
                assert_eq!(marker["row_id"], 2);
                let turn_id = marker["turn_id"].as_str().expect("a projected turn id");
                assert_eq!(marker["message_id"], format!("{turn_id}-row-1"));
                assert_eq!(marker["turn_status"], "complete");
                // A running reply that is still a marker prefix stays hidden.
                let mut growing = view.history.clone();
                let turn = growing.turns.last_mut().unwrap();
                turn.status = mercury_engine::Status::Running;
                if let mercury_engine::Entry::Assistant { text, .. } = turn.entries.last_mut().unwrap() {
                    *text = "`[SI".into();
                }
                let projected = transcript(&chat, &growing, Some(&view.authority));
                assert_eq!(projected[1]["display_kind"], "hidden", "{projected:?}");
                assert_eq!(projected[1]["text"], "", "{projected:?}");
                // A steer and an ordinary answer do not resurrect the earlier marker.
                let mut steered = view.history.clone();
                let turn = steered.turns.last_mut().unwrap();
                turn.entries.push(mercury_engine::Entry::User { text: "steer".into() });
                turn.entries.push(mercury_engine::Entry::Assistant {
                    text: "A real answer.".into(), calls: vec![], continuation: None,
                });
                let projected = transcript(&chat, &steered, Some(&view.authority));
                assert_eq!(projected[1]["display_kind"], "hidden", "{projected:?}");
                assert_eq!(projected[3]["text"], "A real answer.", "{projected:?}");
                // A human steer asking for the literal marker keeps the earlier automation
                // marker hidden and shows the interactive reply.
                let mut literal = steered.clone();
                let turn = literal.turns.last_mut().unwrap();
                turn.entries.push(mercury_engine::Entry::User { text: "print [SILENT]".into() });
                turn.entries.push(mercury_engine::Entry::Assistant {
                    text: "[SILENT]".into(), calls: vec![], continuation: None,
                });
                let projected = transcript(&chat, &literal, Some(&view.authority));
                assert_eq!(projected[1]["display_kind"], "hidden", "{projected:?}");
                assert_eq!(projected[5]["text"], "[SILENT]", "a steered reply is interactive");
                // The inverse: the same marker in an ordinary chat stays visible.
                let ordinary = transcript(&chat, &view.history, None);
                assert_eq!(ordinary[1]["text"], "`[SILENT]`", "{ordinary:?}");
                // An empty trailing entry does not hide an earlier marker from the preview check.
                let mut trailing = view.history.clone();
                trailing.turns.last_mut().unwrap().entries.push(mercury_engine::Entry::Assistant {
                    text: String::new(), calls: vec![], continuation: None,
                });
                assert_eq!(visible_last_reply(&trailing, Some(&view.authority)), None);
                // A settled steer is interactive delivery, so its literal marker is quoted.
                let mut hold = ReplyHold::for_turn(true);
                assert_eq!(hold.chunk("[SILENT]"), None);
                assert_eq!(hold.boundary(), None);
                let stream = TurnStream {
                    first_tool_feedback: None, unattended: false, silence_eligible: true,
                    hold, approval_context: None, id: "turn".into(),
                    identity: receipt.effect_identity(&gateway.shared.profile_id, &chat),
                    segment: 0, offset: 0, sealed: Default::default(),
                    tools: Default::default(), results: Default::default(),
                };
                let turn = view.history.turns.last().unwrap().clone();
                assert_eq!(settled_reply(&stream, Some(&turn), "complete"), ("`[SILENT]`".into(), false));
                quiet_chat = Some(chat.clone());
                assert_eq!(transcript(&chat, &view.history, Some(&view.authority)), rows);
                drop(view);
                let page = stored_transcript_page(&gateway.shared.library, &chat, &json!({}), &session).unwrap();
                assert_eq!(page["count"], 2);
                for key in ["role", "row_id", "message_id", "display_kind", "text", "turn_status"] {
                    assert_eq!(page["messages"][1][key], rows[1][key], "{key}");
                }
            } else {
                normal_chat = Some(chat.clone());
                assert_eq!(result.delivery.unwrap().status, DeliveryStatus::MissingRoute);
                let view = lock(&session.view);
                let rows = transcript(&chat, &view.history, Some(&view.authority));
                assert_eq!(rows.len(), 2, "{rows:?}");
                assert_eq!(rows[1]["text"], "done");
                assert_eq!(rows[1]["display_kind"], serde_json::Value::Null);
                let receipt = view.authority.receipts.iter()
                    .find(|receipt| receipt.input_id.as_deref() == Some(format!("cron:{}", result.id).as_str()))
                    .expect("the run's admission");
                assert_eq!(receipt.result.as_ref().unwrap()["silenced"], serde_json::Value::Null);
            }
        }
        // Previews: an automation marker is not a reply, and an ordinary chat keeps it.
        let human = gateway.shared.library.create_session(None, None).unwrap();
        mercury_engine::restore_conversation(&human.directory, json!({"version":1,"turns":[{
            "prompt":"print the marker","model":"fixture",
            "entries":[{"role":"assistant","text":"[SILENT]","calls":[]}],
            "status":{"state":"complete"}}]})).unwrap();
        let peer = Peer {
            id: new_id(), events: Arc::default(), stop: CancellationToken::new(), canonical: true,
            local_native: true, principal: None, allow_unattached: false,
            verified_identity: None, member: None, provider_admin: true,
        };
        let listed = gateway.shared.dispatch("session.list", &json!({"scope":"stored","limit":100}), &peer).await.unwrap();
        let row = |id: &str| listed["sessions"].as_array().unwrap().iter()
            .find(|row| row["id"] == id).cloned().unwrap();
        assert_eq!(row(quiet_chat.as_deref().unwrap())["last_reply"], Value::Null);
        assert_eq!(row(normal_chat.as_deref().unwrap())["last_reply"], "done");
        assert_eq!(row(&human.id)["last_reply"], "[SILENT]");
        let url = format!("{}/api/sessions?limit=100", gateway.http_url());
        let page: Value = reqwest::Client::new().get(url)
            .bearer_auth(gateway.token()).send().await.unwrap().json().await.unwrap();
        let row = |id: &str| page["sessions"].as_array().unwrap().iter()
            .find(|row| row["id"] == id).cloned().unwrap();
        assert_eq!(row(quiet_chat.as_deref().unwrap())["last_reply_preview"], Value::Null);
        assert_eq!(row(normal_chat.as_deref().unwrap())["last_reply_preview"], "done");
        assert_eq!(row(&human.id)["last_reply_preview"], "[SILENT]");
        gateway.shutdown().await.unwrap();
        server.abort();
        // A restart reads the verdict from the durable admission, not from this process.
        let (gateway, server) = isolated_gateway(dir.path()).await;
        let chat = quiet_chat.expect("the quiet run's chat");
        let session = gateway.shared.session(&chat).await.unwrap();
        {
            let view = lock(&session.view);
            let rows = transcript(&chat, &view.history, Some(&view.authority));
            assert_eq!(rows.len(), 2, "{rows:?}");
            assert_eq!(rows[1]["display_kind"], "hidden");
            assert_eq!(rows[1]["text"], "");
        }
        gateway.shutdown().await.unwrap();
        server.abort();
    }

    /// A completed quiet routine run and the chat it produced.
    async fn quiet_run_chat(gateway: &RunningGateway) -> String {
        let store = &gateway.shared.scheduler;
        let job = store.create(cron::Draft {
            prompt: "quiet".into(), paused: true, ..Default::default()
        }, chrono::Utc::now()).unwrap();
        let claim = store.claim_gateway_now(&job.id, "quiet", chrono::Utc::now()).unwrap();
        run(gateway.shared.clone(), store.clone(), claim).await.unwrap();
        store.runs(&job.id).unwrap().pop().unwrap().gateway_session.unwrap()
    }

    /// Append entries to the only turn of a stored chat, the shape a reload reads.
    fn append_to_stored_turn(directory: &Path, entries: &[Value]) {
        let mut saved = mercury_engine::conversation_json(directory).unwrap().expect("the chat's record");
        saved["turns"][0]["entries"].as_array_mut().unwrap().extend_from_slice(entries);
        mercury_engine::restore_conversation(directory, saved).unwrap();
    }

    fn listing_peer() -> Peer {
        Peer {
            id: new_id(), events: Arc::default(), stop: CancellationToken::new(), canonical: true,
            local_native: true, principal: None, allow_unattached: false,
            verified_identity: None, member: None, provider_admin: true,
        }
    }

    /// The previews a stored chat carries, from the RPC list and the REST list.
    async fn listed_previews(gateway: &RunningGateway, chat: &str) -> (Value, Value) {
        let listed = gateway.shared
            .dispatch("session.list", &json!({"scope":"stored","limit":100}), &listing_peer()).await.unwrap();
        let last_reply = listed["sessions"].as_array().unwrap().iter()
            .find(|row| row["id"] == chat).map(|row| row["last_reply"].clone()).unwrap();
        let page: Value = reqwest::Client::new()
            .get(format!("{}/api/sessions?limit=100", gateway.http_url()))
            .bearer_auth(gateway.token()).send().await.unwrap().json().await.unwrap();
        let preview = page["sessions"].as_array().unwrap().iter()
            .find(|row| row["id"] == chat).map(|row| row["last_reply_preview"].clone()).unwrap();
        (last_reply, preview)
    }

    #[tokio::test]
    async fn a_steered_routine_keeps_its_literal_reply_across_a_reload() {
        let dir = tempfile::tempdir().unwrap();
        let (gateway, server) = isolated_gateway(dir.path()).await;
        let chat = quiet_run_chat(&gateway).await;
        let run_dir = gateway.shared.library.session_dir(&chat).unwrap();
        // The stored shape of an automation turn a human interrupted: the marker the routine
        // produced, then the request for the literal marker and the answer to that request.
        append_to_stored_turn(&run_dir, &[
            json!({"role":"user","text":"print the literal marker"}),
            json!({"role":"assistant","text":"[SILENT]","calls":[]}),
        ]);
        gateway.shutdown().await.unwrap();
        server.abort();

        let (gateway, server) = isolated_gateway(dir.path()).await;
        // Both list paths read the stored record here: the chat is not open in this gateway.
        let (last_reply, preview) = listed_previews(&gateway, &chat).await;
        assert_eq!(last_reply, "[SILENT]", "the steered reply is the chat's last reply");
        assert_eq!(preview, "[SILENT]", "and the preview of it");
        let session = gateway.shared.session(&chat).await.unwrap();
        {
            let view = lock(&session.view);
            let rows = transcript(&chat, &view.history, Some(&view.authority));
            assert_eq!(rows.len(), 4, "{rows:?}");
            assert_eq!(rows[1]["display_kind"], "hidden", "the automation marker stays withheld");
            assert_eq!(rows[1]["text"], "");
            assert_eq!(rows[1]["row_id"], 2, "the marker keeps its row and message id");
            assert_eq!(rows[3]["text"], "[SILENT]", "the steered reply is interactive delivery");
            assert_eq!(rows[3]["display_kind"], Value::Null, "{rows:?}");
        }
        let page = stored_transcript_page(&gateway.shared.library, &chat, &json!({}), &session).unwrap();
        assert_eq!(page["messages"][1]["display_kind"], "hidden", "{page:?}");
        assert_eq!(page["messages"][3]["text"], "[SILENT]");
        gateway.shutdown().await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn an_empty_trailing_entry_keeps_a_silenced_marker_out_of_the_previews() {
        let dir = tempfile::tempdir().unwrap();
        let (gateway, server) = isolated_gateway(dir.path()).await;
        let chat = quiet_run_chat(&gateway).await;
        let run_dir = gateway.shared.library.session_dir(&chat).unwrap();
        // The marker is the last nonempty reply even when an empty assistant entry follows it,
        // so the visibility check and the preview text have to read that same row.
        append_to_stored_turn(&run_dir, &[json!({"role":"assistant","text":"","calls":[]})]);
        gateway.shutdown().await.unwrap();
        server.abort();

        let (gateway, server) = isolated_gateway(dir.path()).await;
        let (last_reply, preview) = listed_previews(&gateway, &chat).await;
        assert_eq!(last_reply, Value::Null, "the silenced marker is not a reply");
        assert_eq!(preview, Value::Null);
        let session = gateway.shared.session(&chat).await.unwrap();
        {
            let view = lock(&session.view);
            let rows = transcript(&chat, &view.history, Some(&view.authority));
            assert_eq!(rows[1]["display_kind"], "hidden", "{rows:?}");
            assert_eq!(rows[2]["text"], "", "{rows:?}");
        }
        gateway.shutdown().await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn a_routine_run_after_archiving_uses_a_new_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let (gateway, server) = isolated_gateway(dir.path()).await;
        let store = &gateway.shared.scheduler;
        let job = store.create(cron::Draft {
            prompt: "scheduled".into(), paused: true, ..Default::default()
        }, chrono::Utc::now()).unwrap();
        let first = store.claim_gateway_now(&job.id, "before-archive", chrono::Utc::now()).unwrap();
        run(gateway.shared.clone(), store.clone(), first).await.unwrap();
        let old = routine_for(&gateway.shared, &job.id, job.title()).await.unwrap();
        let old_id = lock(&old.summary).id.clone();
        assert_eq!(read_record(&old.dir).unwrap().history.turns.len(), 1);
        gateway.shared.library.set_archived(&old_id, true).unwrap();

        let second = store.claim_gateway_now(&job.id, "after-archive", chrono::Utc::now()).unwrap();
        run(gateway.shared.clone(), store.clone(), second).await.unwrap();
        let current = routine_for(&gateway.shared, &job.id, job.title()).await.unwrap();
        let current_id = lock(&current.summary).id.clone();
        assert_ne!(current_id, old_id);
        assert_eq!(read_record(&current.dir).unwrap().history.turns.len(), 1);
        assert!(gateway.shared.library.session(&old_id).unwrap().archived);
        assert_eq!(read_record(&old.dir).unwrap().history.turns.len(), 1);
        server.abort();
    }

    #[tokio::test]
    async fn recovering_a_published_run_keeps_its_routine_destination() {
        let dir = tempfile::tempdir().unwrap();
        let (gateway, server) = isolated_gateway(dir.path()).await;
        let store = &gateway.shared.scheduler;
        let (claim, _) = bound_claim(&gateway).await;
        let turn = mercury_engine::Turn { message_times: vec![],
            prompt: "scheduled".into(), context: String::new(), attachments: vec![], model: "fixture".into(),
            entries: vec![mercury_engine::Entry::Assistant { continuation: None, text: "done".into(), calls: vec![] }],
            status: mercury_engine::Status::Complete,
        };
        assert!(matches!(
            publish_routine_turn(&gateway.shared, store, &claim, &turn, None).await.unwrap(),
            RoutinePublication::Settled(None)
        ));
        let saved = store.gateway_claims().unwrap().into_iter()
            .find(|saved| saved.run.id == claim.run.id).unwrap();
        let archived_id = saved.run.gateway_routine_session.as_deref().unwrap();
        let archived = gateway.shared.library.set_archived(archived_id, true).unwrap();
        let replacement = routine_for(&gateway.shared, &claim.job.id, claim.job.title()).await.unwrap();
        assert_ne!(lock(&replacement.summary).id, archived_id);

        assert!(matches!(
            publish_routine_turn(&gateway.shared, store, &saved, &turn, None).await.unwrap(),
            RoutinePublication::Settled(None)
        ));
        assert_eq!(read_record(&archived.directory).unwrap().history.turns.len(), 1);
        assert!(read_record(&replacement.dir).unwrap().history.turns.is_empty());
        server.abort();
    }

    #[tokio::test]
    async fn scheduled_runs_appear_as_cron_chats_for_stock_clients() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let run = library.create_session(None, Some("Run · nightly")).unwrap();
        Settings { source: "scheduled".into(), ..Default::default() }.save(&run.directory).unwrap();
        let mut history = mercury_engine::History::default();
        history.turns.push(mercury_engine::Turn { message_times: vec![],
            prompt: "scheduled".into(), context: String::new(), attachments: vec![], model: "fixture".into(),
            entries: vec![mercury_engine::Entry::Assistant { continuation: None, text: "done".into(), calls: vec![] }], status: mercury_engine::Status::Complete,
        });
        mercury_engine::restore_conversation(&run.directory, serde_json::to_value(&history).unwrap()).unwrap();
        let (gateway, server) = isolated_gateway(dir.path()).await;
        let sidebar: Value = reqwest::Client::new()
            .get(format!("{}/api/profiles/sessions/sidebar?recents_profile=default&recents_exclude=cron", gateway.http_url()))
            .bearer_auth(gateway.token()).send().await.unwrap().json().await.unwrap();
        let ids = |list: &Value| list["sessions"].as_array().unwrap().iter().map(|s| s["id"].as_str().unwrap().to_owned()).collect::<Vec<_>>();
        assert_eq!(ids(&sidebar["cron"]), [run.id.clone()], "{sidebar}");
        assert!(!ids(&sidebar["recents"]).contains(&run.id), "{sidebar}");
        server.abort();
    }

    async fn wait_for_receipt(shared: &Shared, session: &LiveSession, input: &str, status: &str) {
        timeout(Duration::from_secs(5), async {
            while shared.submission_receipt(session, input).is_none_or(|receipt| receipt["status"] != status) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.unwrap();
    }

    #[tokio::test]
    async fn missing_workdirs_settle_new_and_previously_bound_claims() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("removed-workspace");
        fs::create_dir(&workspace).unwrap();
        let library = Library::open(dir.path()).unwrap();
        let store = Store::open_gateway(dir.path()).unwrap();
        let mut run_ids = Vec::new();
        let mut unbound_id = None;
        for bound in [false, true] {
            let job = store.create(cron::Draft {
                prompt: "must not execute".into(), workdir: Some(workspace.clone()), paused: true,
                ..Default::default()
            }, chrono::Utc::now()).unwrap();
            let claim = store.claim_gateway_now(&job.id, &format!("missing-{bound}"), chrono::Utc::now()).unwrap();
            if bound {
                let summary = library.create_session(None, None).unwrap();
                Settings { source: "scheduled".into(), cwd: Some(workspace.clone()), model: Some("fixture".into()), ..Default::default() }
                    .save(&summary.directory).unwrap();
                store.bind_gateway_session(&claim.run.id, &summary.id).unwrap();
                store.begin(&claim, chrono::Utc::now()).unwrap();
            } else { unbound_id = Some(claim.run.id.clone()); }
            run_ids.push((job.id, claim.run.id));
        }
        fs::remove_dir(&workspace).unwrap();
        drop(store);
        let view = Store::open_view(dir.path()).unwrap();
        let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
        let mut gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        timeout(Duration::from_secs(5), async {
            loop {
                if run_ids.iter().all(|(job, id)| view.runs(job).unwrap().iter().any(|run| run.id == *id && run.status == RunStatus::Failed)) { break; }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.unwrap();
        let scheduler = gateway.scheduler_task.take().unwrap();
        scheduler.abort();
        let _ = scheduler.await;
        assert!(gateway.shared.scheduler.gateway_claims().unwrap().is_empty());
        for (job, _) in &run_ids {
            let run = view.runs(job).unwrap().into_iter().next().unwrap();
            assert!(run.error.unwrap().contains("working directory"));
            if Some(&run.id) == unbound_id.as_ref() { assert!(run.gateway_session.is_none()); }
        }
        let job = view.create(cron::Draft { prompt: "next job".into(), schedule: "every 1m".into(), ..Default::default() }, chrono::Utc::now()).unwrap();
        let due = cron::instant(job.next_run_at.as_deref().unwrap()).unwrap();
        assert_eq!(gateway.shared.scheduler.claim_due(due).unwrap().len(), 1, "failed workspaces must release scheduler capacity");
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn cancelling_active_run_does_not_interrupt_its_followup() {
        let dir = tempfile::tempdir().unwrap();
        let (gateway, server) = isolated_gateway(dir.path()).await;
        let (claim, session) = bound_claim(&gateway).await;
        let submission = format!("cron:{}", claim.run.id);
        gateway.shared.submit_background(session.clone(), "slow".into(), submission.clone(), false, None, None).await.unwrap();
        gateway.shared.submit_background(session.clone(), "slow".into(), "followup".into(), false, None, None).await.unwrap();
        wait_for_receipt(&gateway.shared, &session, &submission, "started").await;
        wait_for_receipt(&gateway.shared, &session, "followup", "queued").await;
        gateway.shared.scheduler.cancel(&claim.run.id).unwrap();
        timeout(Duration::from_secs(5), run(gateway.shared.clone(), gateway.shared.scheduler.clone(), claim.clone())).await.unwrap().unwrap();
        wait_for_receipt(&gateway.shared, &session, "followup", "started").await;
        {
            let view = lock(&session.view);
            assert!(!view.cancel.as_ref().unwrap().is_cancelled(), "a later admission owns this cancellation token");
            assert_eq!(view.authority.receipts.iter().find(|receipt| receipt.input_id.as_deref() == Some("followup")).unwrap().status, "started");
        }
        assert_eq!(gateway.shared.scheduler.runs(&claim.job.id).unwrap()[0].status, RunStatus::Cancelled);
        drop(session);
        gateway.shutdown().await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn cancelling_queued_run_does_not_interrupt_the_active_user_turn() {
        let dir = tempfile::tempdir().unwrap();
        let (gateway, server) = isolated_gateway(dir.path()).await;
        let (claim, session) = bound_claim(&gateway).await;
        let submission = format!("cron:{}", claim.run.id);
        gateway.shared.submit_background(session.clone(), "slow".into(), "active-user".into(), false, None, None).await.unwrap();
        gateway.shared.submit_background(session.clone(), "scheduled".into(), submission.clone(), false, None, None).await.unwrap();
        gateway.shared.scheduler.cancel(&claim.run.id).unwrap();
        timeout(Duration::from_secs(5), run(gateway.shared.clone(), gateway.shared.scheduler.clone(), claim.clone())).await.unwrap().unwrap();
        {
            let view = lock(&session.view);
            assert!(!view.cancel.as_ref().unwrap().is_cancelled());
            assert_eq!(view.authority.receipts.iter().find(|receipt| receipt.input_id.as_deref() == Some(&submission)).unwrap().outcome.as_deref(), Some("cancelled"));
        }
        assert_eq!(gateway.shared.scheduler.runs(&claim.job.id).unwrap()[0].status, RunStatus::Cancelled);
        drop(session);
        gateway.shutdown().await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn missing_workdir_does_not_resubmit_or_settle_an_uncertain_admission() {
        let dir = tempfile::tempdir().unwrap();
        let (gateway, server) = isolated_gateway(dir.path()).await;
        let (claim, session) = bound_claim(&gateway).await;
        let submission = format!("cron:{}", claim.run.id);
        gateway.shared.submit_background(session.clone(), "scheduled".into(), submission.clone(), false, None, None).await.unwrap();
        wait_for_receipt(&gateway.shared, &session, &submission, "terminal").await;
        let workers = std::mem::take(&mut *lock(&gateway.shared.turns));
        for worker in workers { worker.await.unwrap(); }
        let id = lock(&session.summary).id.clone();
        let workspace = lock(&session.settings).cwd.clone().unwrap();
        let path = session.dir.clone();
        gateway.shared.sessions.lock().await.remove(&id);
        drop(session);
        let mut record = mercury_engine::conversation_json(&path).unwrap().unwrap();
        record["authority"]["receipts"][0]["status"] = json!("started");
        record["authority"]["receipts"][0]["outcome"] = Value::Null;
        record["authority"]["receipts"][0]["result"] = Value::Null;
        record["turns"][0]["status"] = json!({"state":"running"});
        mercury_engine::restore_conversation(&path, record.clone()).unwrap();
        fs::remove_dir(&workspace).unwrap();

        assert!(run(gateway.shared.clone(), gateway.shared.scheduler.clone(), claim.clone()).await.is_err());
        assert_eq!(mercury_engine::conversation_json(&path).unwrap().unwrap(), record, "an uncertain admission must retain its original identity and disposition");
        assert_eq!(gateway.shared.scheduler.runs(&claim.job.id).unwrap()[0].status, RunStatus::Running);
        gateway.shared.scheduler.finish(&claim, Outcome::Cancelled { reason: "test complete".into() }, chrono::Utc::now()).unwrap();
        gateway.shutdown().await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn completed_run_publishes_after_restart_without_its_provider_or_workspace() {
        use mercury_engine::cron::{Draft, RunStatus};
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, Router::new().route("/v1/chat/completions", post(model))).await.unwrap(); });
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("removed-workspace");
        fs::create_dir(&workspace).unwrap();
        let view = Store::open_view(dir.path()).unwrap();
        let job = view.create(Draft { name: "Recovery".into(), prompt: "scheduled".into(), workdir: Some(workspace.clone()), paused: true, ..Draft::default() }, chrono::Utc::now()).unwrap();
        let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: base, model: "fixture".into(), api_key: String::new() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        let routine = routine_for(&gateway.shared, &job.id, job.title()).await.unwrap();
        let routine_id = lock(&routine.summary).id.clone();
        gateway.shared.submit_background(routine.clone(), "slow".into(), "block-routine".into(), false, None, None).await.unwrap();
        let claim = gateway.shared.scheduler.claim_gateway_now(&job.id, "manual-once", chrono::Utc::now()).unwrap();
        gateway.shared.scheduler_notify.notify_one();
        timeout(Duration::from_secs(20), async { loop {
            let run = view.runs(&job.id).unwrap().into_iter().find(|run| run.id == claim.run.id).unwrap();
            if let Some(id) = run.gateway_session {
                let session = gateway.shared.session(&id).await.unwrap();
                if gateway.shared.submission_receipt(&session, &format!("cron:{}", run.id)).is_some_and(|receipt| receipt["status"] == "terminal") { break; }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }}).await.unwrap();
        assert_eq!(view.runs(&job.id).unwrap()[0].status, RunStatus::Running);
        drop(routine);
        gateway.shutdown().await.unwrap();
        fs::remove_dir(&workspace).unwrap();
        let invalid = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: String::new(), model: "fixture".into(), api_key: String::new() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), invalid)).await.unwrap();
        timeout(Duration::from_secs(20), async { loop {
            if view.runs(&job.id).unwrap().iter().any(|run| run.status == RunStatus::Completed) { break; }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }}).await.unwrap();
        let routine = gateway.shared.session(&routine_id).await.unwrap();
        let history = lock(&routine.view).history.clone();
        assert_eq!(history.turns.iter().filter(|turn| turn.prompt == "scheduled").count(), 1);
        assert_eq!(view.runs(&job.id).unwrap().len(), 1);
        drop(routine);
        gateway.shutdown().await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn a_script_only_job_finishes_without_the_model() {
        use mercury_engine::cron::{Draft, RunStatus};
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("scripts")).unwrap();
        fs::write(dir.path().join("scripts/report.py"), "print('disk ok')").unwrap();
        let view = Store::open_view(dir.path()).unwrap();
        let job = view.create(Draft { script: "report.py".into(), no_agent: true, paused: true, ..Draft::default() }, chrono::Utc::now()).unwrap();
        assert_eq!(job.title(), "report.py");
        let draft = job.draft();
        assert!(draft.no_agent && draft.script == "report.py");
        // Nothing listens here: a model request would fail the run.
        let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        gateway.shared.scheduler.claim_gateway_now(&job.id, "manual-script", chrono::Utc::now()).unwrap();
        gateway.shared.scheduler_notify.notify_one();
        let run = timeout(Duration::from_secs(30), async { loop {
            let run = view.runs(&job.id).unwrap().remove(0);
            if !run.status.live() { break run; }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }}).await.unwrap();
        assert_eq!(run.status, RunStatus::Completed, "{}", run.output);
        assert_eq!(run.output, "disk ok");
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn an_admitted_script_job_recovers_without_repeating_preflight() {
        let dir = tempfile::tempdir().unwrap();
        let (gateway, server) = isolated_gateway(dir.path()).await;
        let (claim, session) = bound_claim_for(&gateway, cron::Draft {
            prompt: "scheduled".into(), script: "missing-after-restart.py".into(), paused: true,
            ..Default::default()
        }).await;
        let submission = format!("cron:{}", claim.run.id);
        gateway.shared.submit_background(session.clone(), "scheduled".into(), submission.clone(), false, None, None).await.unwrap();
        wait_for_receipt(&gateway.shared, &session, &submission, "terminal").await;
        run(gateway.shared.clone(), gateway.shared.scheduler.clone(), claim.clone()).await.unwrap();
        assert_eq!(gateway.shared.scheduler.runs(&claim.job.id).unwrap()[0].status, RunStatus::Completed);
        assert_eq!(lock(&session.view).history.turns.len(), 1);
        drop(session);
        gateway.shutdown().await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn shutdown_stops_preflight_and_restart_does_not_repeat_its_effects() {
        let dir = tempfile::tempdir().unwrap();
        let scripts = dir.path().join("scripts");
        fs::create_dir(&scripts).unwrap();
        fs::write(scripts.join("slow.py"), "from pathlib import Path\nimport time\np = Path(__file__).with_name('starts')\np.write_text(str(int(p.read_text()) + 1) if p.exists() else '1')\ntime.sleep(30)\n").unwrap();
        let view = Store::open_view(dir.path()).unwrap();
        let job = view.create(cron::Draft {
            script: "slow.py".into(), no_agent: true, paused: true, ..Default::default()
        }, chrono::Utc::now()).unwrap();
        let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config.clone())).await.unwrap();
        gateway.shared.scheduler.claim_gateway_now(&job.id, "manual-script", chrono::Utc::now()).unwrap();
        gateway.shared.scheduler_notify.notify_one();
        timeout(Duration::from_secs(10), async {
            while fs::read_to_string(scripts.join("starts")).ok().as_deref() != Some("1") {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await.unwrap();
        timeout(Duration::from_secs(5), gateway.shutdown()).await.unwrap().unwrap();
        assert_eq!(view.runs(&job.id).unwrap()[0].status, RunStatus::Running);
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        timeout(Duration::from_secs(5), async {
            while view.runs(&job.id).unwrap()[0].status.live() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await.unwrap();
        assert_eq!(view.runs(&job.id).unwrap()[0].status, RunStatus::Failed);
        assert_eq!(fs::read_to_string(scripts.join("starts")).unwrap(), "1");
        gateway.shutdown().await.unwrap();
    }
}
