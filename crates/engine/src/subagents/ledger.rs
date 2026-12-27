use super::Progress;
use anyhow::{Context, Result, ensure};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

fn unfinished(status: &str) -> bool {
    matches!(status, "queued" | "running" | "cancelling")
}

#[derive(Clone)]
pub struct DelegationControls(Arc<Ledger>);

struct Ledger {
    path: PathBuf,
    state: Mutex<State>,
    changed: Notify,
    #[cfg(test)]
    child_events: Mutex<Option<async_channel::WeakSender<crate::Event>>>,
}

#[derive(Default)]
struct State {
    records: BTreeMap<String, Progress>,
    cancellations: BTreeMap<String, CancellationToken>,
    /// Live steer channels keyed by exact task ID, registered by the
    /// child runner for the span of the child's turn and removed when
    /// it settles. A row without an entry is not accepting a steer.
    steer_senders: BTreeMap<String, async_channel::Sender<crate::TurnCorrection>>,
    running: BTreeSet<String>,
    closed: bool,
    /// A failed durable write to report once on the next turn, such as a recovery rewrite that
    /// could not land on a full disk. The last committed file still holds the rows it read.
    storage_warning: Option<String>,
    /// The spawn-pause flag and its wakeup, held behind an `Arc` so a
    /// child ledger can adopt its parent's handle instead of copying
    /// the value once at child start (see `adopt_paused_from`).
    /// Loads and stores through one ledger are serialized by that
    /// ledger's lock, but an ancestor's store goes through the
    /// ancestor's lock, so it can land between this ledger's
    /// `enqueue` check and insert. `start` rechecks the flag after
    /// persisting and narrows the remaining window to the span
    /// between that recheck and the insert, with no await or file
    /// IO in between.
    paused: Arc<(AtomicBool, Notify)>,
}

impl DelegationControls {
    pub(crate) fn open(conversation: &Path) -> Result<Self> {
        let path = conversation.join("delegations.json");
        let mut records: BTreeMap<String, Progress> = match fs::File::open(&path) {
            Ok(file) => {
                serde_json::from_reader(file).context("Invalid conversation delegations")?
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(error) => return Err(error).context("Could not read conversation delegations"),
        };
        let mut recovered = false;
        for progress in records.values_mut() {
            // Older ledgers could save a failed continuation as recovered on a sibling's write.
            if progress.status == "failed" && let Some(saved) = &mut progress.recovery {
                saved.recovered = false;
            }
            if !unfinished(&progress.status) {
                continue;
            }
            if progress.status == "cancelling" && let Some(saved) = &mut progress.recovery {
                saved.stopped = true;
            }
            progress.status = "interrupted".into();
            progress.summary =
                Some("The conversation owner ended before the child settled.".into());
            progress.current_tool = None;
            progress.updated_at = super::now();
            recovered = true;
        }
        let mut storage_warning = None;
        if recovered && let Err(error) = persist(&path, &records) {
            // The rows read are complete and already recovered in memory: a failed rewrite must not
            // stop the conversation opening. The next turn reports the save that did not land.
            storage_warning = Some(crate::storage_cause::refused(
                "Could not save the recovered conversation delegations",
                &error,
            ));
        }
        Ok(Self(Arc::new(Ledger {
            path,
            state: Mutex::new(State {
                records,
                storage_warning,
                ..State::default()
            }),
            changed: Notify::new(),
            #[cfg(test)]
            child_events: Mutex::default(),
        })))
    }

    /// Exercise the live child channel without keeping it open or using a real account.
    #[cfg(test)]
    pub(super) fn child_events(&self) -> &Mutex<Option<async_channel::WeakSender<crate::Event>>> {
        &self.0.child_events
    }

    /// The one report of a failed durable delegation save, taken once by the next turn.
    pub fn take_storage_warning(&self) -> Option<String> {
        self.0.state.lock().unwrap().storage_warning.take()
    }

    /// Deliver the one report of a failed durable delegation save when the bounded event channel
    /// has room, keeping it pending otherwise so a full channel never loses it.
    pub fn deliver_storage_warning(&self, events: &async_channel::Sender<crate::Event>) {
        let mut state = self.0.state.lock().unwrap();
        let Some(warning) = state.storage_warning.clone() else {
            return;
        };
        if events.try_send(crate::Event::Warning(warning)).is_ok() {
            state.storage_warning = None;
        }
    }

    pub fn list(&self, id: Option<&str>) -> Vec<Progress> {
        let mut result: Vec<_> = self
            .0
            .state
            .lock()
            .unwrap()
            .records
            .values()
            .filter(|row| id.is_none_or(|id| row.id == id || row.delegation_id == id))
            .cloned()
            .collect();
        result.sort_by(|left, right| {
            (left.started_at, &left.delegation_id, left.task_index).cmp(&(
                right.started_at,
                &right.delegation_id,
                right.task_index,
            ))
        });
        result
    }

    pub fn has_running_jobs(&self) -> bool {
        !self.0.state.lock().unwrap().cancellations.is_empty()
    }

    /// Whether new spawns are paused. Running children are unaffected.
    pub fn is_paused(&self) -> bool {
        self.0.state.lock().unwrap().paused.0.load(Ordering::SeqCst)
    }

    /// Pause or unpause new spawns, returning the new state. Children that
    /// already started keep running; queued children fail to start while
    /// paused instead of running. A queued child waiting for a
    /// concurrency slot is woken through the shared handle and settles
    /// promptly instead of waiting for the slot to free.
    pub fn set_paused(&self, paused: bool) -> bool {
        let handle = {
            let state = self.0.state.lock().unwrap();
            state.paused.0.store(paused, Ordering::SeqCst);
            state.paused.clone()
        };
        handle.1.notify_waiters();
        self.0.changed.notify_waiters();
        paused
    }

    /// Adopt another ledger's pause flag, replacing this ledger's handle
    /// with a clone of `other`'s. Records, the on-disk ledger and the
    /// change notification stay per-ledger; only the flag and its wakeup
    /// are shared, so a pause set on an ancestor after this ledger's
    /// owner started is seen by this ledger's `enqueue`/`start` checks
    /// (and, transitively, by ledgers that adopt from it). Children
    /// already running keep running. A queued child waiting for a
    /// concurrency slot is woken through the shared handle when the
    /// pause lands and settles as interrupted instead of starting; an
    /// unpause wakeup makes it recheck and keep waiting for the slot.
    pub(crate) fn adopt_paused_from(&self, other: &DelegationControls) {
        let shared = other.0.state.lock().unwrap().paused.clone();
        self.0.state.lock().unwrap().paused = shared;
        // Only this ledger needs to resubscribe to the new pause handle.
        self.0.changed.notify_waiters();
    }

    pub fn cancel(&self, id: Option<&str>) -> Result<usize> {
        self.stop_matching(|row| id.is_none_or(|id| row.id == id || row.delegation_id == id))
    }

    /// A parent stop must fence a retry even between discovering and claiming it.
    /// Ordinary background jobs continue to have their own cancel control.
    pub fn stop_automatic_resume(&self) -> Result<usize> {
        self.stop_matching(|row| row.recovery.as_ref().is_some_and(|saved| {
            saved.automatic || row.status == "interrupted"
        }))
    }

    fn stop_matching(&self, matches: impl Fn(&Progress) -> bool) -> Result<usize> {
        let mut state = self.0.state.lock().unwrap();
        let mut updated = state.records.clone();
        let mut ids = Vec::new();
        for row in updated.values_mut().filter(|row| matches(row)) {
            match row.status.as_str() {
                "queued" | "running" => row.status = "cancelling".into(),
                "interrupted" if row.recovery.as_ref().is_some_and(|saved| !saved.stopped) => {}
                _ => continue,
            }
            if let Some(saved) = &mut row.recovery {
                saved.stopped = true;
            }
            row.updated_at = super::now();
            ids.push(row.id.clone());
        }
        if ids.is_empty() {
            return Ok(0);
        }
        let result = persist(&self.0.path, &updated);
        state.records = updated;
        for id in &ids {
            if let Some(cancel) = state.cancellations.get(id) {
                cancel.cancel();
            }
        }
        self.0.changed.notify_waiters();
        result?;
        Ok(ids.len())
    }

    pub(super) fn owner(&self) -> &Path {
        self.0.path.parent().expect("conversation directory")
    }

    pub(super) fn bind(&self, row: &mut Progress, scope: [u8; 32]) -> Result<()> {
        let mut state = self.0.state.lock().unwrap();
        let mut updated = state.records.clone();
        let live = updated.get_mut(&row.id).context("The child disappeared")?;
        ensure!(live.status == "running" && live.recovery.is_none(), "The child stopped");
        let recovery = super::Recovery::new(scope);
        live.recovery = Some(recovery.clone());
        persist(&self.0.path, &updated)?;
        state.records = updated;
        row.recovery = Some(recovery);
        Ok(())
    }

    pub(crate) fn candidates(&self) -> Vec<Progress> {
        self.list(None).into_iter().filter(|row| {
            row.background && row.status == "interrupted"
                && row.recovery.as_ref().is_some_and(super::Recovery::automatic_candidate)
        }).take(super::MAX_TASKS).collect()
    }

    pub(super) fn resume(
        &self, row: &mut Progress, automatic: bool, parent: &CancellationToken,
    ) -> Result<CancellationToken> {
        let mut state = self.0.state.lock().unwrap();
        ensure!(!state.closed && !parent.is_cancelled(), "The conversation is stopping");
        ensure!(!state.paused.0.load(Ordering::SeqCst), "Delegation spawning is paused");
        ensure!(state.records.get(&row.id) == Some(row) && row.status == "interrupted"
            && row.background, "Choose an interrupted background child in this conversation");
        let saved = row.recovery.as_mut().context("This child predates safe continuation")?;
        ensure!(!automatic || saved.automatic_candidate(), "Automatic continuation was stopped");
        saved.attempts = saved.attempts.checked_add(1).context("Too many continuations")?;
        saved.automatic = automatic;
        saved.stopped = false;
        row.status = "queued".into();
        row.updated_at = super::now();
        row.summary = None;
        let mut updated = state.records.clone();
        updated.insert(row.id.clone(), row.clone());
        persist(&self.0.path, &updated)?;
        state.records = updated;
        let token = parent.child_token();
        state.cancellations.insert(row.id.clone(), token.clone());
        Ok(token)
    }

    pub async fn wait_idle(&self) {
        loop {
            let changed = self.0.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if !self.has_running_jobs() {
                return;
            }
            changed.await;
        }
    }

    /// Register the steer channel for one child's live turn. The child
    /// runner calls this before the turn starts and
    /// `unregister_steer_sender` when it settles.
    pub fn register_steer_sender(
        &self,
        id: &str,
        sender: async_channel::Sender<crate::TurnCorrection>,
    ) {
        self.0
            .state
            .lock()
            .unwrap()
            .steer_senders
            .insert(id.to_owned(), sender);
    }

    pub fn unregister_steer_sender(&self, id: &str) {
        self.0.state.lock().unwrap().steer_senders.remove(id);
    }

    /// Whether this ledger's row for `id` is running with a live steer
    /// channel registered.
    pub fn accepting_steer(&self, id: &str) -> bool {
        let state = self.0.state.lock().unwrap();
        state.steer_senders.contains_key(id)
            && state
                .records
                .get(id)
                .is_some_and(|row| row.status == "running")
    }

    /// Deliver one steering message to the running child named by exact
    /// task ID in this ledger. Returns false — delivering nothing —
    /// when the ID is unknown here (including a delegation ID, which
    /// names several children), the child is not running, no channel
    /// is registered, or the channel is full or closed.
    pub fn steer(&self, id: &str, text: String) -> bool {
        let state = self.0.state.lock().unwrap();
        if !state
            .records
            .get(id)
            .is_some_and(|row| row.status == "running")
        {
            return false;
        }
        let Some(sender) = state.steer_senders.get(id) else {
            return false;
        };
        sender.try_send(crate::TurnCorrection::Steer(text)).is_ok()
    }

    pub fn interrupt_all(&self) {
        // A service shutdown is not an explicit operator stop. Preserve any existing
        // stop decision but leave other unfinished jobs eligible after reopening.
        let mut state = self.0.state.lock().unwrap();
        state.closed = true;
        for token in state.cancellations.values() {
            token.cancel();
        }
    }

    pub(super) fn enqueue(
        &self,
        batch: &[Progress],
        parent: &CancellationToken,
    ) -> Result<Vec<CancellationToken>> {
        let mut state = self.0.state.lock().unwrap();
        ensure!(!state.closed, "The conversation owner is stopping");
        ensure!(
            !state.paused.0.load(Ordering::SeqCst),
            "Delegation spawning is paused; clear the pause before spawning new children"
        );
        let mut updated = state.records.clone();
        for row in batch {
            ensure!(
                updated.insert(row.id.clone(), row.clone()).is_none(),
                "Duplicate delegation task ID"
            );
        }
        persist(&self.0.path, &updated)?;
        state.records = updated;
        let tokens = batch
            .iter()
            .map(|row| {
                let token = parent.child_token();
                state.cancellations.insert(row.id.clone(), token.clone());
                token
            })
            .collect();
        Ok(tokens)
    }

    pub(super) async fn start(
        &self,
        progress: &mut Progress,
        limit: usize,
        cancel: &CancellationToken,
    ) -> Result<bool> {
        loop {
            let changed = self.0.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let pause_handle;
            let pause_changed;
            {
                let mut state = self.0.state.lock().unwrap();
                // Subscribe under the same lock as adoption. notify_waiters
                // reaches this future from creation, even before its first poll.
                pause_handle = state.paused.clone();
                pause_changed = pause_handle.1.notified();
                let blocked = || cancel.is_cancelled() || pause_handle.0.load(Ordering::SeqCst);
                if blocked() {
                    return Ok(false);
                }
                let running = state
                    .running
                    .iter()
                    .filter(|id| state.records[*id].role == progress.role)
                    .count();
                if running < limit {
                    let mut updated = state.records.clone();
                    let row = updated
                        .get_mut(&progress.id)
                        .context("Delegation task disappeared")?;
                    row.status = "running".into();
                    row.updated_at = super::now();
                    if row.recovery.is_none() {
                        row.started_at = row.updated_at;
                    }
                    let started = row.clone();
                    persist(&self.0.path, &updated)?;
                    // Recheck after persisting: an ancestor's pause
                    // store does not take this ledger's lock and a
                    // cancellation may likewise land while the file
                    // was written. No await sits between this
                    // recheck and the insert below.
                    if blocked() {
                        // The child never started. Keep disk in sync with the queued row.
                        persist(&self.0.path, &state.records)?;
                        return Ok(false);
                    }
                    *progress = started;
                    state.records = updated;
                    state.running.insert(progress.id.clone());
                    return Ok(true);
                }
            }
            tokio::select! {
                _ = changed => {}
                _ = pause_changed => {}
                _ = cancel.cancelled() => return Ok(false),
            }
        }
    }

    pub(super) fn finish(&self, mut progress: Progress) -> Result<Progress> {
        let mut state = self.0.state.lock().unwrap();
        let live = state.records.get(&progress.id).context("The child disappeared")?;
        let attempt = |row: &Progress| row.recovery.as_ref().map_or(0, |r| r.attempts);
        ensure!(unfinished(&live.status) && attempt(live) == attempt(&progress),
            "The child attempt already settled");
        let stopped = live.status == "cancelling" || (live.recovery.as_ref().is_some_and(|r| r.automatic)
            && state.cancellations.get(&progress.id).is_some_and(CancellationToken::is_cancelled));
        progress.recovery.clone_from(&live.recovery);
        if let Some(saved) = &mut progress.recovery {
            if stopped {
                saved.stopped = true;
                saved.last_stopped_outcome = progress.summary.clone();
            }
            saved.recovered = !stopped && saved.attempts > 0 && progress.status == "completed";
        }
        if stopped {
            progress.status = "interrupted".into();
        }
        progress.current_tool = None;
        progress.updated_at = super::now();
        state.cancellations.remove(&progress.id);
        state.steer_senders.remove(&progress.id);
        state.running.remove(&progress.id);
        let id = progress.id.clone();
        state.records.insert(id.clone(), progress.clone());
        let saved = persist(&self.0.path, &state.records);
        if let Err(error) = &saved {
            progress.status = "failed".into();
            progress.summary = Some(format!("{error:#}"));
            if let Some(saved) = &mut progress.recovery {
                saved.recovered = false;
            }
            // Background work has no waiting caller to surface this error.
            if progress.background {
                state.storage_warning.get_or_insert_with(|| {
                    crate::storage_cause::refused("Could not save conversation delegations", error)
                });
            }
            state.records.insert(id, progress.clone());
        }
        self.0.changed.notify_waiters();
        saved?;
        Ok(progress)
    }
}

fn persist(path: &Path, records: &BTreeMap<String, Progress>) -> Result<()> {
    let parent = path
        .parent()
        .context("Conversation delegation file has no directory")?;
    (|| -> Result<()> {
        let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
        serde_json::to_writer(&mut temporary, records)?;
        temporary.write_all(b"\n")?;
        temporary.as_file().sync_all()?;
        crate::history::persist_with_retry(temporary, path)?;
        Ok(())
    })()
    .context("Could not save conversation delegations")
}

#[tokio::test]
async fn recovery_marks_only_unfinished_owned_children_interrupted() {
    let directory = tempfile::tempdir().unwrap();
    let controls = DelegationControls::open(directory.path()).unwrap();
    let mut running = Progress {
        id: "a".into(),
        role: "default".into(),
        status: "queued".into(),
        ..Default::default()
    };
    let mut settled = Progress {
        id: "b".into(),
        role: "default".into(),
        status: "queued".into(),
        ..Default::default()
    };
    let cancel = CancellationToken::new();
    let tokens = controls
        .enqueue(&[running.clone(), settled.clone()], &cancel)
        .unwrap();
    assert!(tokio::time::timeout(
        std::time::Duration::from_secs(3),
        controls.start(&mut running, 2, &tokens[0])
    ).await.unwrap().unwrap());
    settled.status = "completed".into();
    settled.summary = Some("A saved result".into());
    controls.finish(settled).unwrap();
    drop(controls);

    let recovered = DelegationControls::open(directory.path()).unwrap();
    assert!(!recovered.has_running_jobs());
    assert_eq!(recovered.list(Some("a"))[0].status, "interrupted");
    let rows = recovered.list(Some("b"));
    assert_eq!(rows[0].status, "completed");
    assert_eq!(rows[0].summary.as_deref(), Some("A saved result"));
    assert_eq!(recovered.cancel(Some("a")).unwrap(), 0);
}

#[test]
fn shutting_down_cancels_queued_work_and_prevents_new_work() {
    let directory = tempfile::tempdir().unwrap();
    let controls = DelegationControls::open(directory.path()).unwrap();
    let task = Progress {
        id: "first".into(),
        status: "queued".into(),
        ..Default::default()
    };
    let parent = CancellationToken::new();
    let tokens = controls.enqueue(&[task], &parent).unwrap();
    controls.interrupt_all();
    assert!(tokens[0].is_cancelled());
    assert!(!parent.is_cancelled());
    let late = Progress {
        id: "late".into(),
        status: "queued".into(),
        ..Default::default()
    };
    assert!(controls.enqueue(&[late], &parent).is_err());
}

#[tokio::test]
async fn steering_reaches_only_a_running_child_in_this_ledger() {
    let directory = tempfile::tempdir().unwrap();
    let controls = DelegationControls::open(directory.path()).unwrap();
    let task = |id: &str| Progress {
        id: id.into(),
        role: "default".into(),
        status: "queued".into(),
        ..Default::default()
    };
    let (mut running, queued) = (task("running"), task("queued"));
    let tokens = controls
        .enqueue(&[running.clone(), queued.clone()], &CancellationToken::new())
        .unwrap();
    assert!(tokio::time::timeout(
        std::time::Duration::from_secs(3),
        controls.start(&mut running, 2, &tokens[0])
    )
    .await
    .unwrap()
    .unwrap());
    let (tx, rx) = async_channel::bounded(4);
    assert!(!controls.accepting_steer("running"));
    assert!(!controls.steer("running", "not ready".into()));
    controls.register_steer_sender("running", tx.clone());
    controls.register_steer_sender("queued", tx);
    assert!(controls.accepting_steer("running"));
    assert!(!controls.accepting_steer("queued"));
    assert!(controls.steer("running", "focus on tests".into()));
    assert!(matches!(
        rx.try_recv(),
        Ok(crate::TurnCorrection::Steer(ref text)) if text == "focus on tests"
    ));
    // Queued, unknown, and non-task ids deliver nothing anywhere.
    assert!(!controls.steer("queued", "too early".into()));
    assert!(!controls.steer("missing", "nobody".into()));
    controls.unregister_steer_sender("running");
    assert!(!controls.accepting_steer("running"));
    assert!(!controls.steer("running", "closed".into()));
    assert!(rx.try_recv().is_err());
    running.status = "completed".into();
    controls.finish(running).unwrap();
    assert!(!controls.accepting_steer("running"));
    assert!(!controls.steer("running", "too late".into()));
}

#[tokio::test]
async fn a_concurrency_slot_is_shared_by_children_of_the_same_role() {
    use std::{pin::pin, time::Duration};

    let directory = tempfile::tempdir().unwrap();
    let controls = DelegationControls::open(directory.path()).unwrap();
    let task = |id: &str, role: &str| Progress {
        id: id.into(),
        role: role.into(),
        status: "queued".into(),
        ..Default::default()
    };
    let (mut first, mut second, mut other) = (
        task("first", "research"),
        task("second", "research"),
        task("other", "writer"),
    );
    let tokens = controls
        .enqueue(&[first.clone(), second.clone(), other.clone()], &CancellationToken::new())
        .unwrap();
    let deadline = Duration::from_secs(3);
    assert!(tokio::time::timeout(deadline, controls.start(&mut first, 1, &tokens[0]))
        .await.unwrap().unwrap());
    let mut queued = pin!(controls.start(&mut second, 1, &tokens[1]));
    assert!(futures_util::poll!(&mut queued).is_pending());
    assert!(tokio::time::timeout(deadline, controls.start(&mut other, 1, &tokens[2]))
        .await.unwrap().unwrap());
    first.status = "completed".into();
    controls.finish(first).unwrap();
    assert!(tokio::time::timeout(deadline, queued).await.unwrap().unwrap());
}

#[test]
fn when_the_ledger_cannot_save_a_result_its_live_status_reports_failure() {
    let directory = tempfile::tempdir().unwrap();
    let controls = DelegationControls::open(directory.path()).unwrap();
    let mut task = Progress {
        id: "a".into(),
        status: "queued".into(),
        ..Default::default()
    };
    controls.enqueue(std::slice::from_ref(&task), &CancellationToken::new()).unwrap();
    let path = directory.path().join("delegations.json");
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    task.status = "completed".into();
    let error = controls.finish(task).unwrap_err();
    assert!(!controls.has_running_jobs());
    let failed = controls.list(Some("a"));
    assert_eq!(failed[0].status, "failed");
    assert_eq!(failed[0].summary, Some(format!("{error:#}")));
    assert!(controls.take_storage_warning().is_none());
}

#[tokio::test]
async fn paused_spawning_is_refused_while_a_running_child_is_unaffected() {
    let directory = tempfile::tempdir().unwrap();
    let controls = DelegationControls::open(directory.path()).unwrap();
    let task = |id: &str| Progress {
        id: id.into(),
        role: "default".into(),
        status: "queued".into(),
        ..Default::default()
    };
    let (mut running, mut queued) = (task("running"), task("queued"));
    let tokens = controls
        .enqueue(&[running.clone(), queued.clone()], &CancellationToken::new())
        .unwrap();
    assert!(tokio::time::timeout(
        std::time::Duration::from_secs(3),
        controls.start(&mut running, 2, &tokens[0])
    )
    .await
    .unwrap()
    .unwrap());
    assert!(controls.set_paused(true));
    assert!(controls.is_paused());

    // New spawns are refused while paused, and a queued child does not start.
    let refused = controls
        .enqueue(&[task("late")], &CancellationToken::new())
        .unwrap_err();
    assert!(format!("{refused:#}").contains("paused"), "{refused:#}");
    assert!(!tokio::time::timeout(
        std::time::Duration::from_secs(3),
        controls.start(&mut queued, 2, &tokens[1])
    )
    .await
    .unwrap()
    .unwrap());

    // The already-running child is unaffected and settles normally.
    running.status = "completed".into();
    running.summary = Some("Kept running".into());
    let settled = controls.finish(running).unwrap();
    assert_eq!(settled.status, "completed");
    assert_eq!(controls.list(Some("queued"))[0].status, "queued");

    // Unpausing admits the queued child again.
    assert!(!controls.set_paused(false));
    assert!(!controls.is_paused());
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(!controls.start(&mut queued, 2, &cancelled).await.unwrap());
    assert_eq!(queued.status, "queued");
    assert!(tokio::time::timeout(
        std::time::Duration::from_secs(3),
        controls.start(&mut queued, 2, &tokens[1])
    )
    .await
    .unwrap()
    .unwrap());
    assert_eq!(controls.list(Some("queued"))[0].status, "running");
}

#[tokio::test]
async fn a_delegation_pause_after_a_child_starts_reaches_the_child_ledger() {
    // Parent and child keep separate ledgers; the child adopts the
    // parent's pause flag at start, so a later pause on the parent
    // blocks the child's spawns instead of only seeding its first value.
    let parent_dir = tempfile::tempdir().unwrap();
    let child_dir = tempfile::tempdir().unwrap();
    let parent = DelegationControls::open(parent_dir.path()).unwrap();
    let child = DelegationControls::open(child_dir.path()).unwrap();
    child.adopt_paused_from(&parent);
    let task = |id: &str| Progress {
        id: id.into(),
        role: "default".into(),
        status: "queued".into(),
        ..Default::default()
    };
    let mut queued = task("queued");
    let tokens = child
        .enqueue(std::slice::from_ref(&queued), &CancellationToken::new())
        .unwrap();

    parent.set_paused(true);
    assert!(child.is_paused());
    let refused = child
        .enqueue(&[task("late")], &CancellationToken::new())
        .unwrap_err();
    assert!(format!("{refused:#}").contains("paused"), "{refused:#}");
    // A grandchild queued before the pause never starts while paused.
    assert!(!tokio::time::timeout(
        std::time::Duration::from_secs(3),
        child.start(&mut queued, 2, &tokens[0])
    )
    .await
    .unwrap()
    .unwrap());

    // Sharing is transitive down the subtree and lifts together.
    let grandchild_dir = tempfile::tempdir().unwrap();
    let grandchild = DelegationControls::open(grandchild_dir.path()).unwrap();
    grandchild.adopt_paused_from(&child);
    assert!(grandchild.is_paused());
    parent.set_paused(false);
    assert!(!child.is_paused() && !grandchild.is_paused());
    grandchild
        .enqueue(&[task("late")], &CancellationToken::new())
        .unwrap();
}

#[tokio::test]
async fn a_slot_waiting_child_settles_when_an_ancestor_pauses() {
    use std::{pin::pin, time::Duration};

    // The child ledger shares the parent's pause handle. A grandchild
    // parked waiting for a concurrency slot must be woken by an
    // ancestor pause and settle now (as if paused at entry) instead
    // of hanging until the running sibling finishes.
    let parent_dir = tempfile::tempdir().unwrap();
    let child_dir = tempfile::tempdir().unwrap();
    let parent = DelegationControls::open(parent_dir.path()).unwrap();
    let child = DelegationControls::open(child_dir.path()).unwrap();
    child.adopt_paused_from(&parent);
    let task = |id: &str| Progress {
        id: id.into(),
        role: "default".into(),
        status: "queued".into(),
        ..Default::default()
    };
    let (mut running, mut waiting) = (task("running"), task("waiting"));
    let tokens = child
        .enqueue(&[running.clone(), waiting.clone()], &CancellationToken::new())
        .unwrap();
    let deadline = Duration::from_secs(3);
    assert!(tokio::time::timeout(deadline, child.start(&mut running, 1, &tokens[0]))
        .await
        .unwrap()
        .unwrap());
    let settled = {
        let mut slot_wait = pin!(child.start(&mut waiting, 1, &tokens[1]));
        assert!(futures_util::poll!(&mut slot_wait).is_pending());

        // An unpause wakeup only rechecks: the slot is still taken, so
        // the waiter parks again instead of starting or settling.
        parent.set_paused(false);
        assert!(futures_util::poll!(&mut slot_wait).is_pending());

        parent.set_paused(true);
        tokio::time::timeout(deadline, &mut slot_wait)
            .await
            .expect("slot-waiting child must settle promptly when an ancestor pauses")
    };
    assert!(!settled.unwrap());
    assert_eq!(child.list(Some("waiting"))[0].status, "queued");
    assert_eq!(child.list(Some("running"))[0].status, "running");

    // Adopting an already paused parent must also wake the parked child.
    parent.set_paused(false);
    let replacement_dir = tempfile::tempdir().unwrap();
    let replacement = DelegationControls::open(replacement_dir.path()).unwrap();
    replacement.set_paused(true);
    {
        let mut slot_wait = pin!(child.start(&mut waiting, 1, &tokens[1]));
        assert!(futures_util::poll!(&mut slot_wait).is_pending());
        child.adopt_paused_from(&replacement);
        assert!(!tokio::time::timeout(deadline, &mut slot_wait).await.unwrap().unwrap());
    }

    // Unpausing and freeing the slot admits the waiter again.
    replacement.set_paused(false);
    let mut done = running.clone();
    done.status = "completed".into();
    child.finish(done).unwrap();
    assert!(tokio::time::timeout(deadline, child.start(&mut waiting, 1, &tokens[1]))
        .await
        .unwrap()
        .unwrap());
}

#[test]
fn an_unreadable_delegation_ledger_cannot_be_treated_as_empty() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("delegations.json");
    #[cfg(unix)]
    std::os::unix::fs::symlink("delegations.json", &path).unwrap();
    #[cfg(not(unix))]
    fs::create_dir(&path).unwrap();
    assert!(DelegationControls::open(directory.path()).is_err());
}

#[tokio::test]
async fn a_failed_checkpoint_save_keeps_the_committed_rows_and_a_retry_admits_once() {
    use crate::subagents::tests::no_room;

    let directory = tempfile::tempdir().unwrap();
    let controls = DelegationControls::open(directory.path()).unwrap();
    let first = Progress {
        id: "first".into(),
        role: "default".into(),
        status: "queued".into(),
        ..Default::default()
    };
    controls
        .enqueue(std::slice::from_ref(&first), &CancellationToken::new())
        .unwrap();
    let committed = fs::read(directory.path().join("delegations.json")).unwrap();

    let blocked = no_room(directory.path());
    let second = Progress {
        id: "second".into(),
        role: "default".into(),
        status: "queued".into(),
        ..Default::default()
    };
    // A failed checkpoint save is reported as that save, and the child it refused is not half
    // admitted: repeated failures leave no record or slot behind, and the retry admits it once.
    for _ in 0..2 {
        let error = controls
            .enqueue(std::slice::from_ref(&second), &CancellationToken::new())
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("Could not save conversation delegations"),
            "{error:#}"
        );
        assert_eq!(controls.list(None), vec![first.clone()]);
        assert_eq!(
            fs::read(directory.path().join("delegations.json")).unwrap(),
            committed,
            "the last committed checkpoint stays readable byte for byte"
        );
    }

    blocked.release();
    controls
        .enqueue(std::slice::from_ref(&second), &CancellationToken::new())
        .unwrap();
    let reopened = DelegationControls::open(directory.path()).unwrap();
    let ids: Vec<_> = reopened.list(None).into_iter().map(|row| row.id).collect();
    assert_eq!(ids, ["first", "second"], "the retried save admits the child once");
}

#[tokio::test]
async fn a_failed_recovery_rewrite_opens_the_conversation_and_reports_it_once() {
    use crate::subagents::tests::no_room;

    let directory = tempfile::tempdir().unwrap();
    let controls = DelegationControls::open(directory.path()).unwrap();
    let mut row = Progress {
        id: "first".into(),
        delegation_id: "batch".into(),
        role: "default".into(),
        status: "queued".into(),
        background: true,
        ..Default::default()
    };
    let token = controls
        .enqueue(std::slice::from_ref(&row), &CancellationToken::new())
        .unwrap()
        .remove(0);
    assert!(controls.start(&mut row, 1, &token).await.unwrap());
    controls.bind(&mut row, [3; 32]).unwrap();
    drop(controls);
    let committed = fs::read(directory.path().join("delegations.json")).unwrap();

    let blocked = no_room(directory.path());
    // The committed row is recovered in memory even though its rewrite cannot land: the
    // conversation opens and the next turn reports the save that did not happen.
    let recovered = DelegationControls::open(directory.path()).unwrap();
    let rows = recovered.list(None);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status, "interrupted");
    assert_eq!(crate::subagents::outcome(&rows[0])["stopped"], false);
    let warning = recovered.take_storage_warning().unwrap();
    assert!(
        warning.starts_with("Could not save the recovered conversation delegations."),
        "{warning}"
    );
    assert!(recovered.take_storage_warning().is_none(), "the failed save is reported once");
    assert_eq!(
        fs::read(directory.path().join("delegations.json")).unwrap(),
        committed,
        "the last committed checkpoint stays readable while its rewrite fails"
    );

    blocked.release();
    let healed = DelegationControls::open(directory.path()).unwrap();
    assert_eq!(healed.list(None)[0].status, "interrupted");
    assert!(healed.take_storage_warning().is_none(), "a saved recovery needs no warning");
    let on_disk = fs::read_to_string(directory.path().join("delegations.json")).unwrap();
    assert!(!on_disk.contains("\"running\""), "{on_disk}");
}
