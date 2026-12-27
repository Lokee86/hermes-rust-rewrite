//! Scoped child agent execution and durable parent-owned results.
use crate::{CancellationToken, Config, Entry, Event, History, Session, Status, models::GenerationOptions, settings::ProfileSettings};
use anyhow::{Context, Result, ensure};
use cap_std::{ambient_authority, fs::Dir};
use std::path::Path;
use async_channel::Sender;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{path::PathBuf, time::Duration};

mod budget;
mod execution;
mod ledger;
mod policy;
#[cfg(test)]
mod tests;
pub(crate) use execution::{Parent, delegate};
pub use execution::outcome;
pub use ledger::DelegationControls;
pub use policy::{DelegationRole, DelegationSettings};
pub(crate) use policy::ChildGrant;

pub const MAX_TASKS: usize = 6;
pub const MAX_CONCURRENT: usize = 3;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Progress {
    pub id: String, pub delegation_id: String, pub goal: String,
    /// queued | running | cancelling | completed | failed | interrupted
    pub status: String,
    pub task_index: usize, pub task_count: usize, pub started_at: i64, pub updated_at: i64,
    pub summary: Option<String>, pub current_tool: Option<String>,
    #[serde(alias = "tool_calls")]
    pub tool_count: usize,
    pub preview: String, pub session_dir: PathBuf, pub model: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub route: String,
    #[serde(default)]
    pub background: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery: Option<Recovery>,
}

/// A continuation is a new turn in the same child, never a replay of the old request.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Recovery {
    /// Fingerprint the original owner, directories, grant and resolved provider.
    /// No credentials, endpoint URLs or system instructions enter this record.
    scope: [u8; 32],
    attempts: u32,
    automatic: bool,
    stopped: bool,
    recovered: bool,
    last_stopped_outcome: Option<String>,
}

impl Recovery {
    fn new(scope: [u8; 32]) -> Self {
        Self {
            scope,
            attempts: 0,
            automatic: false,
            stopped: false,
            recovered: false,
            last_stopped_outcome: None,
        }
    }

    fn automatic_candidate(&self) -> bool {
        !self.stopped && self.attempts == 0
    }
}

pub fn spec() -> Value {
    json!({"type":"function","function":{"name":"delegate_task",
        "description":format!("Run up to {MAX_TASKS} independent children under the profile's delegation roles. Foreground tasks return their answers. Use status or cancel with an ID owned by this conversation. Only on explicit request, use continue with one interrupted background child ID to resume its saved work."),
        "parameters":{"type":"object","properties":{
            "action":{"type":"string","enum":["start","status","cancel","continue"],"default":"start"},
            "id":{"type":"string","description":"A child task ID or a delegation ID. Omit for all statuses."},
            "background":{"type":"boolean","description":"Return the task IDs immediately if their role allows background execution."},
            "tasks":{"type":"array","minItems":1,"maxItems":MAX_TASKS,"items":{"type":"object","properties":{
                "goal":{"type":"string","description":"The child's self-contained goal."},
                "context":{"type":"string","description":"Information and constraints for this child."},
                "role":{"type":"string","description":"A configured role. Omit to inherit the parent's role or use the profile default."},
                "route":{"type":"string","description":"An allowed named route. Omit to inherit the parent's route."}
            },"required":["goal"]}}
        }}}})
}

fn now() -> i64 { chrono::Utc::now().timestamp() }

fn validate_tasks(args: &Value) -> Result<Vec<(String, String)>, Value> {
    let tasks = args.get("tasks").and_then(Value::as_array)
        .filter(|tasks| !tasks.is_empty())
        .ok_or_else(|| json!({"error":"Give at least one task with a goal"}))?;
    if tasks.len() > MAX_TASKS { return Err(json!({"error":format!("At most {MAX_TASKS} tasks per delegation")})); }
    tasks.iter().enumerate().map(|(task_index, task)| {
        let goal = task.get("goal").and_then(Value::as_str).map(str::trim).filter(|goal| !goal.is_empty())
            .ok_or_else(|| json!({"error":"Each task must have a nonempty string goal", "task_index":task_index}))?;
        let context = task.get("context").and_then(Value::as_str).unwrap_or_default().trim();
        Ok((goal.to_owned(), context.to_owned()))
    }).collect()
}

#[cfg(test)]
#[test]
fn delegation_tasks_validate_before_normalizing() {
    for args in [json!({}), json!({"tasks":null}), json!({"tasks":{}}), json!({"tasks":[]})] {
        assert!(validate_tasks(&args).unwrap_err().get("error").is_some());
    }
    for invalid in [json!(null), json!([]), json!({}), json!({"goal": 42}), json!({"goal": "  \n "})] {
        let error = validate_tasks(&json!({"tasks":[{"goal":"first"}, invalid, {"goal":"last"}]})).unwrap_err();
        assert!(error.get("error").is_some());
        assert_eq!(error["task_index"], 1);
    }
    let oversized = json!({"tasks": vec![json!({}); MAX_TASKS + 1]});
    let error = validate_tasks(&oversized).unwrap_err();
    assert!(error["error"].as_str().unwrap().contains("At most"));
    assert!(error.get("task_index").is_none());
    assert_eq!(validate_tasks(&json!({"tasks":[
        {"goal":" first ", "context":" context "}, {"goal":"second", "context":42}
    ]})).unwrap(), vec![("first".into(), "context".into()), ("second".into(), "".into())]);
}

/// The model wrote the goal and context. Expanded, their @-references would read files outside the
/// workspace and fetch links without approval; the subagent's tools are confined and approved.
fn child_prompt(goal: &str, context: &str) -> String {
    crate::references::inert(&format!("You are a subagent working for Mercury on one task. Work independently with your tools, then end with a concise final answer for the parent agent.\n\nGoal: {goal}{}",
        if context.is_empty() { String::new() } else { format!("\n\nContext:\n{context}") }))
}

#[cfg(test)]
#[test]
fn a_subagent_prompt_reads_no_files_or_links() {
    let prompt = child_prompt("Summarize @file:/Users/someone/Documents/plan.txt", "Also @url:https://example.com/ and @diff");
    assert!(crate::references::parse(&prompt).is_empty(), "{prompt}");
    assert!(prompt.contains("plan.txt") && prompt.contains("example.com"));
}

impl Session {
    pub(super) fn delegating_parent(&self, provider: &crate::Provider, controls: &crate::TurnControls,
        runtime: &std::sync::Arc<crate::plugins::PluginRuntime>, headroom_tokens: Option<usize>,
    ) -> Parent {
        Parent {
            config: provider.turn_config(),
            options: provider.options().clone(),
            wire: crate::active_provider_route(provider).wire,
            profile: self.profile_root.clone(),
            workspace: self.tools.workspace_root().to_owned(),
            native_enrolled: self.native_enrolled,
            processes: self.processes.as_ref().map(crate::processes::Registry::terminals),
            runtime: runtime.clone(),
            image_plugin: self.image_plugin,
            controls: self.delegation.clone(),
            on_background_plan_limit: controls.on_background_plan_limit.clone(),
            writer: self.writer(),
            settings: self.settings.clone(),
            grant: self.delegation_grant.clone(),
            unattended: controls.unattended || self.scheduled,
            headroom_tokens,
        }
    }
    pub(super) fn resume_children(
        &self, interactive_native: bool, provider: &crate::Provider, controls: &crate::TurnControls,
        runtime: Option<&std::sync::Arc<crate::plugins::PluginRuntime>>,
        cancel: &CancellationToken, events: &Sender<Event>,
    ) {
        // A durable delegation save that failed (a recovery rewrite on a full volume) is
        // reported once, ahead of any continuation of this turn's children. A full event
        // channel keeps it pending for a later turn instead of dropping it.
        self.delegation.deliver_storage_warning(events);
        if interactive_native && self.settings.delegation.auto_resume
            && controls.hosted_lease_expires_at_ms.is_none() && let Some(runtime) = runtime
        {
            let parent = self.delegating_parent(provider, controls, runtime, None);
            execution::resume_automatically(parent, cancel, events);
        }
    }
}

fn check_child_directory(profile: &Path, row: &Progress) -> Result<()> {
    ensure!(
        row.delegation_id.len() == 32
            && row.delegation_id.bytes().all(|c| c.is_ascii_hexdigit())
            && row.task_index < row.task_count
            && row.task_count <= MAX_TASKS
            && row.id == format!("{}-{}", row.delegation_id, row.task_index),
        "Invalid background task identity"
    );
    let root = profile.canonicalize()?.join("subagents");
    let expected = root.join(&row.id);
    ensure!(
        row.session_dir == profile.join("subagents").join(&row.id)
            && row.session_dir.canonicalize()? == expected
            && expected.join("session.lock").symlink_metadata()?.is_file(),
        "Restore the original child directory before continuing"
    );
    Ok(())
}

fn folder_identity(path: &Path) -> Result<(std::path::PathBuf, (u64, u64))> {
    let handle = Dir::open_ambient_dir(path, ambient_authority())?;
    let id = crate::checkpoint::identity(&handle)?.context("Missing folder identity")?;
    Ok((path.canonicalize()?, id))
}

fn child_scope(
    parent: &Parent,
    row: &Progress,
    current: &ProfileSettings,
    config: &Config,
    options: &GenerationOptions,
    wire: Option<crate::cliproxyapi::Wire>,
) -> Result<[u8; 32]> {
    let role = current
        .delegation
        .role(&row.role)
        .context("Delegation role was removed")?;
    let fallbacks = role
        .allow_profile_fallbacks
        .then(|| crate::fallback::routes(&parent.profile, current, true));
    let grant = (
        &row.role,
        role,
        &row.route,
        current.delegation.routes.get(&row.route),
        &current.provider_routing,
        fallbacks,
        &current.approval_mode,
        current.file_tools,
        current.terminal_tools,
        current.memory_tool,
        current.mcp_tools,
        current.max_turns,
    );
    let provider = (
        &config.base_url,
        &config.model,
        config.kind,
        wire,
        &options.api_protocol,
        &options.api_base_url,
        &options.provider_group,
        options.zdr,
        config.commandcode_env_zdr,
    );
    let owner = (
        &row.id,
        &row.goal,
        folder_identity(&parent.profile)?,
        folder_identity(parent.controls.owner())?,
        folder_identity(&parent.workspace)?,
        folder_identity(&row.session_dir)?,
    );
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    hash.update(&serde_json::to_vec(&(owner, grant, provider))?);
    for credential in config.credential_values() {
        hash.update(&(credential.len() as u64).to_be_bytes());
        hash.update(credential.as_bytes());
    }
    Ok(hash.finish().as_ref().try_into().expect("SHA-256 digest"))
}

/// Every call must have its own committed result. Even a stored error from an external
/// service can leave its effect unknown, so only built-in read operations qualify.
fn continuation_prompt(history: &History, max_turns: usize) -> Result<(String, usize, usize)> {
    let last = history
        .turns
        .last()
        .context("The saved child conversation is missing")?;
    ensure!(
        matches!(last.status, Status::Interrupted | Status::Failed(_)),
        "The saved child already finished or is still running"
    );
    let mut calls = 0;
    let mut rounds = 0;
    for turn in &history.turns {
        let mut pending = std::collections::VecDeque::new();
        for entry in &turn.entries {
            match entry {
                Entry::Assistant { calls, .. } if !calls.is_empty() => {
                    ensure!(
                        pending.is_empty(),
                        "Inspect the missing child tool results first"
                    );
                    rounds += 1;
                    pending.extend(calls);
                }
                Entry::Tool { id, name, .. } => {
                    let call = pending
                        .pop_front()
                        .context("Unexpected child tool result")?;
                    ensure!(
                        &call.id == id && &call.name == name,
                        "Child tool result mismatch"
                    );
                    ensure!(
                        matches!(
                            name.as_str(),
                            "list_directory" | "list_files" | "read_file" | "search_files"
                        ),
                        "Inspect prior effects before proceeding. Only saved file reads can be continued"
                    );
                    calls += 1;
                }
                _ => {}
            }
        }
        ensure!(
            pending.is_empty(),
            "A prior tool outcome is unknown. Inspect the child before proceeding"
        );
    }
    ensure!(calls > 0, "No committed child tool step to continue from");
    ensure!(
        rounds < max_turns,
        "The original child tool budget is exhausted"
    );
    Ok(("Continue your original task from the saved tool results above. Do not repeat completed steps. Return a concise final answer to the parent.".into(), calls, max_turns - rounds))
}

fn prepare_child(
    parent: &Parent,
    work: &mut execution::Child,
    row: &mut Progress,
    child: &Session,
    config: &Config,
    options: &GenerationOptions,
    wire: Option<crate::cliproxyapi::Wire>,
) -> Result<(String, usize)> {
    let initial = || child_prompt(&work.goal, &work.context);
    if !row.background {
        return Ok((initial(), 0));
    }
    check_child_directory(&parent.profile, row)?;
    let current = &child.settings;
    let scope = child_scope(parent, row, current, config, options, wire)?;
    let Some(saved) = &row.recovery else {
        ensure!(
            child.history().turns.is_empty(),
            "The new child directory is already in use"
        );
        parent.controls.bind(row, scope)?;
        return Ok((initial(), 0));
    };
    ensure!(
        saved.scope == scope,
        "Restore the original parent, workspace, provider and role before continuing this child"
    );
    ensure!(
        !saved.automatic || current.delegation.auto_resume,
        "Automatic continuation was turned off"
    );
    let limit = work
        .grant
        .limits
        .max_turns
        .unwrap_or(current.max_turns)
        .min(current.max_turns);
    let (prompt, count, remaining) = continuation_prompt(child.history(), limit)?;
    work.grant.limits.max_turns = Some(remaining);
    Ok((prompt, count))
}

fn open_child(
    mut work: execution::Child, progress: &mut Progress, parent: &Parent, config: &crate::Config,
    options: &crate::models::GenerationOptions, wire: Option<crate::cliproxyapi::Wire>,
    cancel: &CancellationToken,
) -> anyhow::Result<(Session, String, usize)> {
    anyhow::ensure!(!cancel.is_cancelled(), "The child was stopped");
    if progress.recovery.is_some() {
        check_child_directory(&parent.profile, progress)?;
    }
    let mut child = Session::open_for_profile_with_enrollment(
        &progress.session_dir, Some(&parent.workspace), &parent.profile, parent.native_enrolled,
    )?;
    let (prompt, previous_calls) = prepare_child(
        parent, &mut work, progress, &child, config, options, wire,
    )?;
    progress.model.clone_from(&config.model);
    child.set_plugin_runtime(parent.runtime.clone());
    child.set_image_plugin(parent.image_plugin);
    child.child = true;
    if work.grant.limits.terminal_tools && let Some(terminals) = &parent.processes {
        child.enable_child_processes(terminals.clone());
    }
    child.delegation_grant = Some(work.grant);
    // Share the parent's pause flag rather than copying its current
    // value: a pause landing after this child starts must still block
    // the child's own spawns (see `DelegationControls::adopt_paused_from`).
    child.delegation.adopt_paused_from(&parent.controls);
    Ok((child, prompt, previous_calls))
}

async fn run_child(
    work: execution::Child, progress: &mut Progress, parent: &Parent,
    events: Option<&Sender<Event>>, cancel: CancellationToken,
) {
    let fail = |p: &mut Progress, why: String| { p.status = "failed".into(); p.summary = Some(why); p.updated_at = now(); };
    let timeout_seconds = work.grant.limits.timeout_seconds;
    let timeout = async move {
        match timeout_seconds {
            Some(seconds) => tokio::time::sleep(Duration::from_secs(seconds)).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(timeout);
    let (config, options, wire) = if let Some(target) = &work.target {
        let routing = crate::settings::ProfileSettings::load(&parent.profile)
            .ok()
            .and_then(|s| s.provider_routing)
            .unwrap_or_default();
        let mut chain = crate::fallback::Chain::new(
            parent.config.clone(), parent.options.clone(), vec![target.clone()],
        ).with_policy(routing);
        let mut tried = Default::default();
        let resolved = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                progress.status = "interrupted".into();
                return;
            }
            _ = &mut timeout => {
                progress.status = "interrupted".into();
                progress.summary = Some("The child could not resolve its route within its time limit.".into());
                return;
            }
            provider = chain.next(&parent.profile, &mut tried) => provider,
        };
        let Some(provider) = resolved else {
            let reason = chain.exhaustion_error(anyhow::anyhow!("Could not resolve delegation route {}", progress.route));
            fail(progress, format!("{reason:#}"));
            return;
        };
        (provider.turn_config(), provider.options().clone(), target.api_mode)
    } else {
        (parent.config.clone(), parent.options.clone(), parent.wire)
    };
    let (mut child, prompt, previous_calls) = match open_child(
        work, progress, parent, &config, &options, wire, &cancel,
    ) {
        Ok(opened) => opened,
        Err(error) => {
            fail(progress, format!("{error:#}"));
            if progress.recovery.is_some() || cancel.is_cancelled() {
                progress.status = "interrupted".into();
            }
            return;
        }
    };
    progress.status = "running".into(); progress.updated_at = now();
    if let Some(events) = events { let _ = events.send(Event::Subagent(progress.clone())).await; }
    let (tx, rx) = async_channel::unbounded();
    #[cfg(test)]
    {
        *parent.controls.child_events().lock().unwrap() = Some(tx.downgrade());
    }
    let forward = tokio::spawn(forward_child_events(
        rx, events.cloned(), progress.clone(), previous_calls, parent.on_background_plan_limit.clone(),
    ));
    let expires_at = crate::hosted_effects::expires_at_ms();
    let mut controls = child_turn_controls(parent.unattended, progress.background, expires_at, wire);
    controls.on_background_plan_limit.clone_from(&parent.on_background_plan_limit);
    // The parent session may steer this child mid-turn: register the
    // correction channel on the parent ledger for the turn's span so
    // `subagent.steer` delivers into the same correction path a parent
    // session steer uses.
    let (steer_tx, steer_rx) = async_channel::bounded(16);
    parent.controls.register_steer_sender(&progress.id, steer_tx);
    // Keep a second receiver handle: `execute` owns the first for the
    // turn and drops it as it returns, which would silently discard
    // steers acknowledged into the channel after the turn's final
    // correction drain. Ours survives so they can be counted below.
    let undelivered_rx = steer_rx.clone();
    controls.corrections = Some(steer_rx);
    let result = {
        let turn = child.execute(config, options, prompt, vec![], tx, cancel.clone(), expires_at.is_none(), controls);
        tokio::pin!(turn);
        tokio::select! {
            outcome = &mut turn => outcome,
            _ = &mut timeout => {
                cancel.cancel();
                turn.await
            }
        }
    };
    let _ = forward.await;
    parent.controls.unregister_steer_sender(&progress.id);
    // Steers acknowledged after the turn's final correction drain
    // never reached the child, and there is no next turn to carry them
    // into. Count what remains buffered so the settled summary can
    // say so instead of the ack silently lying; nothing is
    // re-delivered anywhere.
    let undelivered = drain_steer_count(&undelivered_rx);
    let turn = child.history().turns.last().cloned();
    progress.tool_count = previous_calls + turn.as_ref().map_or(0, |t| t.entries.iter().filter(|e| matches!(e, Entry::Tool { .. })).count());
    progress.current_tool = None; progress.updated_at = now();
    let answer = turn.as_ref().and_then(|t| t.entries.iter().rev().find_map(|e| match e { Entry::Assistant { text, .. } if !text.trim().is_empty() => Some(text.clone()), _ => None }));
    match (result, turn.map(|t| t.status)) {
        (Ok(()), Some(Status::Complete)) => { progress.status = "completed".into(); progress.summary = answer.or(Some("(no answer)".into())); }
        (_, Some(Status::Interrupted)) => { progress.status = "interrupted".into(); progress.summary = answer; }
        (Err(e), _) => fail(progress, format!("{e:#}")),
        (_, Some(Status::Failed(why))) => fail(progress, why),
        _ => fail(progress, "The subagent stopped without an answer".into()),
    }
    progress.summary = note_undelivered_steers(progress.summary.take(), undelivered);
}

async fn forward_child_events(
    rx: async_channel::Receiver<Event>, events: Option<Sender<Event>>, mut live: Progress,
    previous_calls: usize, on_background_limit: Option<crate::PlanLimitHandler>,
) {
    while let Ok(event) = rx.recv().await {
        match event {
            Event::Approval { call, answer, expires_ms } => {
                if let Some(events) = &events {
                    let _ = events.send(Event::Approval { call, answer, expires_ms }).await;
                } else {
                    let _ = answer.try_send(false);
                }
            }
            Event::Snapshot(history) => if let Some(turn) = history.turns.last() {
                let calls: Vec<_> = turn.entries.iter().filter_map(|e| if let Entry::Assistant { calls, .. } = e { Some(calls) } else { None }).flatten().collect();
                let done = turn.entries.iter().filter(|e| matches!(e, Entry::Tool { .. })).count();
                live.tool_count = previous_calls + calls.len();
                live.current_tool = calls.get(done).map(|c| c.name.clone());
                if let Some(Entry::Assistant { text, .. }) = turn.entries.iter().rev().find(|e| matches!(e, Entry::Assistant { text, .. } if !text.is_empty())) {
                    live.preview = text.chars().rev().take(220).collect::<Vec<_>>().into_iter().rev().collect();
                }
                live.updated_at = now();
                if let Some(events) = &events { let _ = events.send(Event::Subagent(live.clone())).await; }
            },
            // A delegated request can exhaust the same plan before its fallback answers.
            Event::PlanLimit(limit) => {
                if let Some(events) = &events
                    && events.send(Event::PlanLimit(limit.clone())).await.is_ok()
                {
                    continue;
                }
                if let Some(report) = &on_background_limit {
                    report(limit);
                }
            }
            Event::Text(_) | Event::Warning(_) | Event::Subagent(_) | Event::MemoryRecall(_) | Event::Usage(_) | Event::Clarification { .. } | Event::Correction { .. } => {}
        }
    }
}

/// Count steering messages still buffered in a settled child's steer
/// channel. Draining only counts; nothing is re-delivered anywhere.
fn drain_steer_count(receiver: &async_channel::Receiver<crate::TurnCorrection>) -> usize {
    let mut count = 0;
    while receiver.try_recv().is_ok() {
        count += 1;
    }
    count
}

fn note_undelivered_steers(summary: Option<String>, undelivered: usize) -> Option<String> {
    if undelivered == 0 {
        return summary;
    }
    let note = format!("{undelivered} steering message(s) arrived too late to deliver");
    Some(match summary {
        Some(text) => format!("{text} [{note}]"),
        None => note,
    })
}

#[test]
fn steer_sent_after_final_drain_is_reported_undelivered() {
    let (tx, rx) = async_channel::bounded(16);
    // The turn's final correction drain already ran: two steers land
    // in the channel afterwards (the false-ack window) and no turn
    // remains to consume them.
    tx.try_send(crate::TurnCorrection::Steer("first".into())).unwrap();
    tx.try_send(crate::TurnCorrection::Steer("second".into())).unwrap();
    let undelivered = drain_steer_count(&rx);
    assert_eq!(undelivered, 2);
    assert_eq!(drain_steer_count(&rx), 0, "draining counts once; nothing is re-delivered");
    assert_eq!(note_undelivered_steers(None, 0), None);
    assert_eq!(note_undelivered_steers(Some("done".into()), 0).as_deref(), Some("done"));
    let noted = note_undelivered_steers(Some("done".into()), undelivered).unwrap();
    assert!(noted.contains("done") && noted.contains("2 steering"), "{noted}");
    assert_eq!(
        note_undelivered_steers(None, 1).as_deref(),
        Some("1 steering message(s) arrived too late to deliver")
    );
}

fn child_turn_controls(
    parent_unattended: bool,
    background: bool,
    expires_at: Option<i64>,
    wire: Option<crate::cliproxyapi::Wire>,
) -> crate::TurnControls {
    crate::TurnControls {
        unattended: parent_unattended || background,
        volatile_history: expires_at.is_some(),
        hosted_lease_expires_at_ms: expires_at,
        delegate_wire: wire,
        ..Default::default()
    }
}

#[test]
fn children_keep_the_parent_lease_and_cannot_prompt_when_unattended() {
    for (unattended, background, expected) in [(true, false, true), (false, true, true), (false, false, false)] {
        let controls = child_turn_controls(unattended, background, Some(42), Some(crate::cliproxyapi::Wire::CodexResponses));
        assert_eq!(controls.unattended, expected);
        assert!(controls.volatile_history);
        assert_eq!(controls.hosted_lease_expires_at_ms, Some(42));
        assert!(matches!(controls.delegate_wire, Some(crate::cliproxyapi::Wire::CodexResponses)));
    }
    let local = child_turn_controls(false, false, None, None);
    assert!(!local.volatile_history);
    assert_eq!(local.hosted_lease_expires_at_ms, None);
}
