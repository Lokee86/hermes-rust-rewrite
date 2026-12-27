use super::{ChildGrant, DelegationControls, Progress, now, run_child, validate_tasks};
use super::budget::Batch;
use crate::{CancellationToken, Config, ConversationWriter, Event, models::GenerationOptions};
use anyhow::{Result, ensure};
use async_channel::Sender;
use serde_json::{Value, json};
use std::{future::Future, path::PathBuf, pin::Pin, sync::Arc};

#[derive(Clone)]
pub(crate) struct Parent {
    pub config: Config,
    pub options: GenerationOptions,
    pub wire: Option<crate::cliproxyapi::Wire>,
    pub profile: PathBuf,
    pub workspace: PathBuf,
    pub native_enrolled: bool,
    pub processes: Option<crate::processes::Terminals>,
    pub runtime: Arc<crate::plugins::PluginRuntime>,
    pub image_plugin: Option<crate::media_tools::ImagePlugin>,
    pub controls: DelegationControls,
    pub on_background_plan_limit: Option<crate::PlanLimitHandler>,
    /// Keep the conversation lock while its child ledger is being updated.
    pub writer: Arc<ConversationWriter>,
    pub settings: crate::settings::ProfileSettings,
    pub grant: Option<ChildGrant>,
    pub unattended: bool,
    /// The prompt tokens the parent's route can still take before it compresses, when known.
    pub headroom_tokens: Option<usize>,
}

pub(super) struct Child {
    pub goal: String,
    pub context: String,
    pub grant: ChildGrant,
    role_config: super::DelegationRole,
    pub target: Option<crate::fallback::FallbackProvider>,
}

/// The boxed future breaks the recursion through child turns. The delegation is polled apart from
/// the parent, so a child turn does not stack its frames on top of the parent turn's.
pub(crate) fn delegate(
    args: Value,
    parent: Parent,
    events: Sender<Event>,
    cancel: CancellationToken,
) -> Pin<Box<dyn Future<Output = Value> + Send>> {
    Box::pin(async move {
        // Boxing the delegation keeps its state out of the wrapper futures' poll frames.
        polled_apart(Box::pin(run(args, parent, events, cancel)))
            .await
            .unwrap_or_else(|| Err(anyhow::anyhow!("The delegation stopped before it finished")))
            .unwrap_or_else(|error| json!({"error":format!("{error:#}")}))
    })
}

type Slot<F> = Arc<std::sync::Mutex<Option<Pin<Box<F>>>>>;

/// Owns work that another task polls. Dropping it drops the work before the drop returns.
struct Owned<F>(Slot<F>);

impl<F> Drop for Owned<F> {
    fn drop(&mut self) {
        let work = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
        drop(work);
    }
}

/// Poll `work` as its own task, with this task's hosted lease and chat route, while this future
/// keeps owning it: a cancelled or dropped parent drops its children before it returns, exactly as
/// when they were polled inline. A panic in `work` resumes here; `None` means the runtime stopped.
async fn polled_apart<F>(work: F) -> Option<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    let lease = crate::hosted_effects::current_lease();
    let route = crate::plugin_worker::current_route();
    let work = crate::hosted_effects::within(lease, async move {
        match route {
            Some(route) => crate::plugin_worker::scope_route(route, work).await,
            None => work.await,
        }
    });
    let owned = Owned(Arc::new(std::sync::Mutex::new(Some(Box::pin(work)))));
    let slot = owned.0.clone();
    let mut task = tokio::task::JoinSet::new();
    task.spawn(std::future::poll_fn(move |context| {
        let mut slot = slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(work) = slot.as_mut() else {
            return std::task::Poll::Ready(None);
        };
        let output = std::task::ready!(work.as_mut().poll(context));
        *slot = None;
        std::task::Poll::Ready(Some(output))
    }));
    joined(task.join_next().await?)
}

/// What the parent gets from the polling task: its output, or `None` when the runtime cancelled
/// it. A panic in the work resumes in the parent.
fn joined<T>(result: Result<Option<T>, tokio::task::JoinError>) -> Option<T> {
    match result {
        Ok(output) => output,
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Err(_) => None,
    }
}

pub fn outcome(progress: &Progress) -> Value {
    let mut result = json!({"id":progress.id,"delegation_id":progress.delegation_id,"task_index":progress.task_index,
        "task_count":progress.task_count,"goal":progress.goal,"status":progress.status,
        "summary":progress.summary,"tool_calls":progress.tool_count,"model":progress.model,
        "role":progress.role,"route":progress.route,"background":progress.background,
        "started_at":progress.started_at,"updated_at":progress.updated_at});
    if let Some(saved) = &progress.recovery {
        result["resume_attempts"] = json!(saved.attempts);
        result["stopped"] = json!(saved.stopped);
        result["recovered"] = json!(saved.recovered);
        if let Some(outcome) = &saved.last_stopped_outcome {
            result["last_stopped_outcome"] = json!(outcome);
        }
    }
    result
}

async fn run(
    args: Value,
    parent: Parent,
    events: Sender<Event>,
    cancel: CancellationToken,
) -> Result<Value> {
    #[cfg(test)]
    tests::DELEGATED_ON.with(|task| task.set(tokio::task::try_id()));
    let id = optional_str(&args, "id")?;
    // One allowance per response: a batch shares what the parent still has left, and every
    // child's summary is bounded against the same envelope.
    let batch = Batch::new(&parent.settings, parent.headroom_tokens);
    match optional_str(&args, "action")?.unwrap_or("start") {
        "status" => {
            let results = parent.controls.list(id);
            return Ok(bounded(json!({"results":results.iter().map(outcome).collect::<Vec<_>>()}), &results, &batch));
        }
        "cancel" => {
            let id = id
                .filter(|id| !id.is_empty())
                .ok_or_else(|| anyhow::anyhow!("Specify a delegation or task ID"))?;
            let cancelled = parent.controls.cancel(Some(id))?;
            let results = parent.controls.list(Some(id));
            return Ok(bounded(json!({"cancelled":cancelled,
                "results":results.iter().map(outcome).collect::<Vec<_>>()}), &results, &batch));
        }
        "continue" => {
            let id = id.ok_or_else(|| anyhow::anyhow!("Specify one interrupted child ID"))?;
            let row = parent.controls.list(Some(id)).into_iter().find(|row| row.id == id)
                .ok_or_else(|| anyhow::anyhow!("Specify one child ID owned by this conversation"))?;
            let row = resume(&parent, row, false, &cancel)?;
            return Ok(bounded(json!({"results":[outcome(&row)]}), &[row], &batch));
        }
        "start" => {}
        _ => anyhow::bail!("Unknown delegation action"),
    }
    let tasks = match validate_tasks(&args) {
        Ok(tasks) => tasks,
        Err(error) => return Ok(error),
    };
    let background = match args.get("background") {
        Some(value) => value
            .as_bool()
            .ok_or_else(|| anyhow::anyhow!("Background must be true or false"))?,
        None => false,
    };
    ensure!(
        !background || (!parent.unattended && crate::hosted_effects::expires_at_ms().is_none()),
        "Background delegation requires an attended native conversation"
    );
    ensure!(
        !parent.controls.is_paused(),
        "Delegation spawning is paused; clear the pause before spawning new children"
    );
    use ring::rand::{SecureRandom, SystemRandom};
    let mut random = [0; 16];
    SystemRandom::new()
        .fill(&mut random)
        .map_err(|_| anyhow::anyhow!("Could not allocate a delegation ID"))?;
    let delegation: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    let count = tasks.len();
    let mut children = Vec::with_capacity(count);
    let mut progress = Vec::with_capacity(count);
    let policy = &parent.settings.delegation;
    for (index, (goal, context)) in tasks.into_iter().enumerate() {
        let input = &args["tasks"][index];
        let role = optional_str(input, "role")?.unwrap_or_else(|| {
            parent
                .grant
                .as_ref()
                .map_or(policy.default_role.as_str(), |grant| grant.role.as_str())
        });
        let route = optional_str(input, "route")?.unwrap_or("parent");
        let child = authorize(&parent, role, route, background, goal.clone(), context)?;
        let target = &child.target;
        let model = target
            .as_ref()
            .map_or(&parent.config.model, |target| &target.model);
        let id = format!("{delegation}-{index}");
        progress.push(Progress {
            id: id.clone(),
            delegation_id: delegation.clone(),
            goal: goal.clone(),
            status: "queued".into(),
            task_index: index,
            task_count: count,
            started_at: now(),
            updated_at: now(),
            session_dir: parent.profile.join("subagents").join(id),
            model: model.clone(),
            role: role.into(),
            route: route.into(),
            background,
            ..Default::default()
        });
        children.push(child);
    }

    ensure!(!cancel.is_cancelled(), "The parent turn was cancelled");
    let live = if background {
        CancellationToken::new()
    } else {
        cancel
    };
    let tokens = parent.controls.enqueue(&progress, &live)?;
    let jobs: Vec<_> = children
        .into_iter()
        .zip(progress.iter().cloned())
        .zip(tokens)
        .map(|((child, row), cancel)| {
            (
                child,
                Completion {
                    controls: parent.controls.clone(),
                    cancel,
                    progress: Some(row),
                },
            )
        })
        .collect();
    for row in &progress {
        let _ = events.send(Event::Subagent(row.clone())).await;
    }
    let results = if background {
        tokio::spawn(run_children(parent, jobs, None));
        progress
    } else {
        run_children(parent, jobs, Some(events)).await
    };
    Ok(bounded(
        json!({"delegation_id":delegation,"results":results.iter().map(outcome).collect::<Vec<_>>()}),
        &results,
        &batch,
    ))
}

/// Keep one delegation response inside the share of its parent's context it may use, before the
/// parent ever reads it. A trimmed result keeps its complete text under its child's own session.
fn bounded(mut payload: Value, results: &[Progress], batch: &Batch) -> Value {
    let sessions: Vec<PathBuf> = results.iter().map(|row| row.session_dir.clone()).collect();
    super::budget::fit(&mut payload, &sessions, batch);
    payload
}

fn authorize(
    parent: &Parent, role: &str, route: &str, background: bool, goal: String, context: String,
) -> Result<Child> {
    let policy = &parent.settings.delegation;
    let configured = policy
        .role(role)
        .ok_or_else(|| anyhow::anyhow!("Unknown delegation role {role}"))?;
    let grant = ChildGrant::child(
        role,
        configured.clone(),
        &parent.settings,
        parent.grant.as_ref(),
        background,
    )?;
    ensure!(
        grant.limits.routes.contains(route),
        "Route {route} is unavailable to role {role}"
    );
    let target = if route == "parent" {
        None
    } else {
        Some(
            policy
                .routes
                .get(route)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("Unknown delegation route {route}"))?,
        )
    };
    Ok(Child { goal, context, grant, role_config: configured, target })
}

pub(crate) fn resume_automatically(parent: Parent, cancel: &CancellationToken, events: &Sender<Event>) {
    if !parent.settings.delegation.auto_resume || parent.controls.is_paused() {
        return;
    }
    for row in parent.controls.candidates() {
        let id = row.id.clone();
        match resume(&parent, row, true, cancel) {
            Ok(row) => { let _ = events.try_send(Event::Subagent(row)); }
            Err(error) => { let _ = events.try_send(Event::Warning(format!(
                "Could not continue child {id}: {error:#}"
            ))); }
        }
    }
}

fn resume(
    parent: &Parent, mut row: Progress, automatic: bool, cancel: &CancellationToken,
) -> Result<Progress> {
    ensure!(!parent.unattended && parent.grant.is_none() && crate::hosted_effects::expires_at_ms().is_none(),
        "Only the attended native parent can continue a background child");
    ensure!(row.session_dir.parent().and_then(std::path::Path::parent) == Some(parent.profile.as_path()),
        "Select the original parent profile before continuing");
    let token = parent.controls.resume(&mut row, automatic, cancel)?;
    let completion = Completion {
        controls: parent.controls.clone(), cancel: token, progress: Some(row.clone()),
    };
    let child = authorize(parent, &row.role, &row.route, true, row.goal.clone(), String::new())
        .and_then(|child| {
            super::check_child_directory(&parent.profile, &row)?;
            super::continuation_prompt(&crate::read_history(&row.session_dir)?, parent.settings.max_turns)?;
            Ok(child)
        });
    match child {
        Ok(child) => {
            tokio::spawn(run_children(parent.clone(), vec![(child, completion)], None));
            Ok(row)
        }
        Err(error) => {
            let mut completion = completion;
            completion.progress = None;
            row.status = "interrupted".into();
            row.summary = Some(format!("Cannot continue: {error:#}"));
            parent.controls.finish(row)?;
            Err(error)
        }
    }
}

fn optional_str<'a>(input: &'a Value, key: &str) -> Result<Option<&'a str>> {
    input
        .get(key)
        .map(|value| {
            value
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("Delegation {key} must be a string"))
        })
        .transpose()
}

struct Completion {
    controls: DelegationControls,
    cancel: CancellationToken,
    progress: Option<Progress>,
}

impl Drop for Completion {
    fn drop(&mut self) {
        if let Some(progress) = self.progress.take() {
            self.cancel.cancel();
            let mut interrupted = progress;
            interrupted.status = "interrupted".into();
            interrupted.summary = Some("The parent stopped waiting for this child.".into());
            if let Err(error) = self.controls.finish(interrupted) {
                eprintln!("Could not save an interrupted delegation: {error:#}");
            }
        }
    }
}

async fn run_children(
    parent: Parent,
    jobs: Vec<(Child, Completion)>,
    events: Option<Sender<Event>>,
) -> Vec<Progress> {
    let _writer = parent.writer.clone();
    let parent = &parent;
    let events = events.as_ref();
    let jobs = jobs.into_iter().map(|(child, mut completion)| async move {
        let mut progress = completion
            .progress
            .as_ref()
            .expect("delegation task exists")
            .clone();
        let ready = if crate::hosted_effects::check().is_ok() {
            completion
                .controls
                .start(
                    &mut progress,
                    child.grant.limits.max_concurrent,
                    &completion.cancel,
                )
                .await
        } else {
            Ok(false)
        };
        match ready {
            Ok(true) => match crate::settings::ProfileSettings::load(&parent.profile) {
                Ok(settings)
                    if settings.delegation.role(&progress.role).as_ref()
                        == Some(&child.role_config)
                        && settings.delegation.routes.get(&progress.route)
                            == child.target.as_ref()
                        && (settings.delegation.auto_resume
                            || !progress.recovery.as_ref().is_some_and(|saved| saved.automatic)) =>
                {
                    run_child(
                        child,
                        &mut progress,
                        parent,
                        events,
                        completion.cancel.clone(),
                    )
                    .await
                }
                _ => {
                    progress.status = if progress.recovery.is_some() { "interrupted" } else { "failed" }.into();
                    progress.summary = Some(
                        "The delegation role or route changed before this child started.".into(),
                    );
                }
            },
            Ok(false) => progress.status = "interrupted".into(),
            Err(error) => {
                progress.status = "failed".into();
                progress.summary = Some(format!("{error:#}"));
            }
        }
        if let Some(summary) = progress.summary.take() {
            progress.summary = Some(parent.settings.bound_tool_result(summary));
        }
        completion.progress = None;
        match completion.controls.finish(progress.clone()) {
            Ok(settled) => progress = settled,
            Err(error) => {
                progress.status = "failed".into();
                progress.summary = Some(format!("{error:#}"));
            }
        }
        if let Some(events) = events {
            let _ = events.send(Event::Subagent(progress.clone())).await;
        }
        progress
    });
    futures_util::future::join_all(jobs).await
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        /// The task a delegation last ran on, for checking that it is not its parent's.
        pub(super) static DELEGATED_ON: std::cell::Cell<Option<tokio::task::Id>> =
            const { std::cell::Cell::new(None) };
    }

    #[tokio::test]
    async fn a_delegation_is_polled_on_its_own_task() {
        let profile = tempfile::tempdir().unwrap();
        let parent = parent(profile.path(), Default::default());
        let (events, _rx) = async_channel::unbounded();
        tokio::spawn(async move {
            let status = delegate(json!({"action":"status"}), parent, events, CancellationToken::new()).await;
            assert_eq!(status["results"], json!([]));
            let (here, delegated) = (tokio::task::try_id(), DELEGATED_ON.with(std::cell::Cell::get));
            assert!(here.is_some() && delegated.is_some() && delegated != here, "{here:?} {delegated:?}");
        }).await.unwrap();
    }

    #[tokio::test]
    async fn a_hosted_parent_cannot_start_a_background_child_through_delegation() {
        let profile = tempfile::tempdir().unwrap();
        let parent = parent(profile.path(), Default::default());
        let (events, _rx) = async_channel::unbounded();
        let cancel = CancellationToken::new();
        let expires = chrono::Utc::now().timestamp_millis() + 30_000;
        let args = json!({"background":true,"tasks":[{"goal":"Should not run"}]});
        let refused = crate::hosted_effects::drive(
            Some(expires), &cancel, delegate(args, parent.clone(), events, cancel.clone()),
        ).await.unwrap().unwrap();
        assert_eq!(refused["error"], "Background delegation requires an attended native conversation");
        assert!(parent.controls.list(None).is_empty());
    }

    #[tokio::test]
    async fn an_unconfirmed_effect_in_the_delegation_reaches_the_hosted_parent() {
        let cancel = CancellationToken::new();
        let expires = chrono::Utc::now().timestamp_millis() + 30_000;
        let settled = crate::hosted_effects::drive(Some(expires), &cancel, polled_apart(async {
            crate::hosted_effects::current_lease().expect("the delegation keeps the lease").mark_unconfirmed();
        })).await;
        assert_eq!(settled, Err(crate::hosted_effects::HostedEffectUnconfirmed));
    }

    #[tokio::test]
    async fn the_delegation_sees_the_parent_chat_route() {
        let route = crate::inference::ProviderRoute { session_id: "parent-chat".into(), ..Default::default() };
        let seen = crate::plugin_worker::scope_route(route, polled_apart(async {
            crate::plugin_worker::current_route().map(|route| route.session_id)
        })).await;
        assert_eq!(seen, Some(Some("parent-chat".into())));
    }

    #[tokio::test]
    async fn a_panic_in_the_delegation_resumes_in_the_parent() {
        let error = tokio::spawn(polled_apart(async { panic!("the child turn panicked") }))
            .await
            .unwrap_err();
        assert_eq!(*error.into_panic().downcast::<&str>().unwrap(), "the child turn panicked");
    }

    #[tokio::test]
    async fn a_cancelled_polling_task_gives_the_parent_none_without_a_panic() {
        let pending = tokio::spawn(std::future::pending::<Option<()>>());
        pending.abort();
        let result = pending.await;
        assert!(result.as_ref().is_err_and(tokio::task::JoinError::is_cancelled));
        let returned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| joined(result)));
        assert!(matches!(returned, Ok(None)), "a cancelled join must return None, not unwind");
    }

    /// Work whose first poll announces itself, then holds the slot until it is released.
    struct Gate {
        log: std::sync::mpsc::Sender<&'static str>,
        entered: Option<std::sync::mpsc::Sender<()>>,
        release: std::sync::mpsc::Receiver<()>,
    }

    impl Future for Gate {
        type Output = ();

        fn poll(mut self: Pin<&mut Self>, _: &mut std::task::Context<'_>) -> std::task::Poll<()> {
            if let Some(entered) = self.entered.take() {
                self.log.send("poll entered").unwrap();
                entered.send(()).unwrap();
                let _ = self.release.recv_timeout(std::time::Duration::from_secs(10));
                self.log.send("poll exited").unwrap();
            }
            std::task::Poll::Pending
        }
    }

    impl Drop for Gate {
        fn drop(&mut self) {
            let _ = self.log.send("work dropped");
        }
    }

    #[test]
    fn dropping_the_parent_during_a_poll_waits_for_the_poll_and_drops_the_work() {
        use std::{sync::mpsc::channel, time::Duration};
        let (finished, watchdog) = channel();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).build().unwrap();
            let (log, order) = channel();
            let ((entered, poll_entered), (release, held)) = (channel(), channel());
            let gate = Gate { log: log.clone(), entered: Some(entered), release: held };
            let mut parent = Box::pin(polled_apart(gate));
            runtime.block_on(std::future::poll_fn(|context| {
                assert!(parent.as_mut().poll(context).is_pending());
                std::task::Poll::Ready(())
            }));
            poll_entered.recv_timeout(Duration::from_secs(10)).expect("the work was never polled");
            let (dropping, drop_started) = channel();
            let releaser = log.clone();
            let releasing = std::thread::spawn(move || {
                drop_started.recv().unwrap();
                // Let the drop reach the slot while the poll still holds it.
                std::thread::sleep(Duration::from_millis(200));
                releaser.send("poll released").unwrap();
                release.send(()).unwrap();
            });
            log.send("drop started").unwrap();
            dropping.send(()).unwrap();
            drop(parent);
            log.send("drop returned").unwrap();
            releasing.join().unwrap();
            drop(log);
            let _ = finished.send(order.try_iter().collect::<Vec<_>>());
        });
        let order = watchdog.recv_timeout(Duration::from_secs(30)).expect("the drop hung or panicked");
        assert_eq!(
            order,
            ["poll entered", "drop started", "poll released", "poll exited", "work dropped", "drop returned"]
        );
    }

    fn parent(profile: &std::path::Path, settings: crate::settings::ProfileSettings) -> Parent {
        let path = profile.join("parent");
        let (writer, _) = ConversationWriter::open(&path).unwrap();
        Parent {
            config: Config::default(),
            options: GenerationOptions::default(),
            wire: None,
            profile: profile.into(),
            workspace: profile.into(),
            native_enrolled: false,
            processes: None,
            runtime: crate::plugins::PluginRuntime::new(profile.into(), None),
            image_plugin: None,
            controls: DelegationControls::open(&path).unwrap(),
            on_background_plan_limit: None,
            writer: Arc::new(writer),
            settings,
            grant: None,
            unattended: false,
            headroom_tokens: None,
        }
    }

    #[tokio::test]
    async fn automatic_resume_is_silent_when_disabled_or_paused() {
        let profile = tempfile::tempdir().unwrap();
        let first = parent(profile.path(), Default::default());
        let cancel = CancellationToken::new();
        let pending = Progress {
            id: "pending".into(),
            status: "queued".into(),
            background: true,
            role: "default".into(),
            route: "parent".into(),
            session_dir: profile.path().join("sessions").join("missing"),
            recovery: Some(crate::subagents::Recovery::new([17; 32])),
            ..Default::default()
        };
        first.controls.enqueue(&[pending], &cancel).unwrap();
        drop(first);

        let mut reopened = parent(profile.path(), Default::default());
        let (events, rx) = async_channel::unbounded();
        let before = reopened.controls.candidates();
        assert_eq!(before.len(), 1);
        for (enabled, paused) in [(false, false), (true, true), (false, true)] {
            reopened.settings.delegation.auto_resume = enabled;
            reopened.controls.set_paused(paused);
            resume_automatically(reopened.clone(), &cancel, &events);
            assert!(rx.is_empty(), "unexpected attempt with enabled={enabled}, paused={paused}");
            assert_eq!(reopened.controls.candidates(), before);
        }

        // Only an enabled, unpaused attempt reaches the missing child and reports it.
        reopened.settings.delegation.auto_resume = true;
        reopened.controls.set_paused(false);
        resume_automatically(reopened.clone(), &cancel, &events);
        assert!(matches!(rx.try_recv(), Ok(Event::Warning(message)) if message.contains("pending")));
        assert_eq!(outcome(&reopened.controls.list(None)[0])["resume_attempts"], 1);
    }

    #[tokio::test]
    async fn tool_cancellation_requires_an_id_and_leaves_other_children_queued() {
        let profile = tempfile::tempdir().unwrap();
        let parent = parent(profile.path(), Default::default());
        let controls = parent.controls.clone();
        let rows = ["first", "second"].map(|id| Progress {
            id: id.into(),
            status: "queued".into(),
            ..Default::default()
        });
        let cancel = CancellationToken::new();
        let tokens = controls.enqueue(&rows, &cancel).unwrap();
        let (events, _rx) = async_channel::unbounded();
        let status = delegate(
            json!({"action":"status","id":"second"}), parent.clone(), events.clone(), cancel.clone(),
        ).await;
        assert_eq!(status["results"], json!([outcome(&rows[1])]));
        let completion = Completion {
            controls: controls.clone(),
            cancel: tokens[1].clone(),
            progress: Some(rows[1].clone()),
        };
        let invalid = delegate(json!({"action":"cancel","id":""}), parent.clone(), events.clone(), cancel.clone()).await;
        assert_eq!(invalid["error"], "Specify a delegation or task ID");
        assert!(!tokens[0].is_cancelled() && !tokens[1].is_cancelled());

        let cancelled = delegate(json!({"action":"cancel","id":"first"}), parent, events, cancel).await;
        assert_eq!(cancelled["cancelled"], 1);
        assert_eq!(cancelled["results"][0]["id"], "first");
        assert!(tokens[0].is_cancelled());
        assert!(!tokens[1].is_cancelled());
        assert_eq!(controls.list(Some("second"))[0].status, "queued");
        drop(completion);
        assert!(tokens[1].is_cancelled());
        assert_eq!(controls.list(Some("second"))[0].status, "interrupted");
    }

    #[tokio::test]
    async fn a_paused_spawn_is_refused_but_status_still_answers() {
        let profile = tempfile::tempdir().unwrap();
        let parent = parent(profile.path(), Default::default());
        parent.controls.set_paused(true);
        let (events, _rx) = async_channel::unbounded();
        let refused = delegate(
            json!({"tasks":[{"goal":"Should not run"}]}),
            parent.clone(),
            events.clone(),
            CancellationToken::new(),
        )
        .await;
        assert!(
            refused["error"].as_str().unwrap().contains("paused"),
            "{refused}"
        );
        assert!(parent.controls.list(None).is_empty());
        let status = delegate(
            json!({"action":"status"}),
            parent,
            events,
            CancellationToken::new(),
        )
        .await;
        assert_eq!(status["results"], json!([]));
    }

    #[tokio::test]
    async fn a_queued_child_never_uses_a_replaced_role_or_route() {
        for change in [
            json!({"roles":{"research":{"routes":["worker"],"max_concurrent":2}}}),
            json!({"routes":{"worker":{"provider":"chat","model":"replacement"}}}),
        ] {
            let profile = tempfile::tempdir().unwrap();
            let original = json!({
                "roles":{"research":{"routes":["worker"]}},
                "routes":{"worker":{"provider":"chat","model":"original"}}
            });
            let mut live = original.clone();
            live.as_object_mut().unwrap().extend(change.as_object().unwrap().clone());
            let settings = crate::settings::ProfileSettings::update(
                profile.path(), json!({"delegation": original}).as_object().unwrap(),
            ).unwrap();
            let role_config = settings.delegation.role("research").unwrap();
            let target = settings.delegation.routes.get("worker").cloned();
            let grant = ChildGrant::child("research", role_config.clone(), &settings, None, false).unwrap();
            let progress = Progress {
                id: "queued".into(),
                role: "research".into(),
                route: "worker".into(),
                status: "queued".into(),
                session_dir: profile.path().join("queued-child"),
                ..Default::default()
            };
            let parent = parent(profile.path(), settings);
            crate::settings::ProfileSettings::update(
                profile.path(), json!({"delegation": live}).as_object().unwrap(),
            ).unwrap();
            let cancel = parent.controls.enqueue(std::slice::from_ref(&progress), &CancellationToken::new())
                .unwrap().remove(0);
            let child = Child { goal: "Run with the original policy".into(), context: String::new(), grant, role_config, target };
            let completion = Completion { controls: parent.controls.clone(), cancel, progress: Some(progress) };
            let settled = tokio::time::timeout(
                std::time::Duration::from_secs(3),
                run_children(parent, vec![(child, completion)], None),
            ).await.unwrap();
            assert_eq!(settled[0].status, "failed");
            assert_eq!(settled[0].summary.as_deref(), Some("The delegation role or route changed before this child started."));
            assert!(!settled[0].session_dir.exists());
        }
    }
}
