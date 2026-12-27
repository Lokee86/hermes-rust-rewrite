use super::*;
use crate::db;
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Duration, Utc};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::Read,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

mod external;
pub use external::{ExternalFire, ExternalReceipt, ExternalTicket};

const MAX_JOBS: usize = 1000;
const MAX_RUNS: usize = 5000;
const MAX_INBOX: usize = 500;
const MAX_INBOX_BYTES: usize = 8 * 1024 * 1024;
const MAX_BYTES: u64 = 32 * 1024 * 1024;
const RUN_COMPLETION_RESERVE: usize = 64 * 1024;
#[derive(Debug, Clone)]
pub struct Store {
    root: PathBuf,
    profile: PathBuf,
    owner: Arc<Owner>,
    gateway: bool,
}
#[derive(Debug)]
struct Owner {
    id: String,
    lock: Option<File>,
}
impl Drop for Owner {
    fn drop(&mut self) {
        if let Some(lock) = &self.lock {
            // Release synchronously before another owner starts on this Windows profile.
            let _ = FileExt::unlock(lock);
        }
    }
}
#[derive(Serialize, Deserialize, Default)]
struct Document {
    #[serde(default)]
    jobs: Vec<Job>,
    #[serde(default)]
    runs: Vec<Run>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    inbox: Vec<InboxItem>,
    #[serde(flatten)]
    extra: BTreeMap<String, serde_json::Value>,
}
mod drafts;
pub use drafts::{DraftConflict, DraftExpired, draft_key_expired, is_draft_key};

mod imports;

const DOCUMENT: &str = "routines";
/// Where routines and their runs were kept before the profile's database.
const LEGACY: &str = "jobs.json";
impl Document {
    fn from_saved(saved: &db::Document) -> Result<Self> {
        const DAMAGED: &str = "Could not read scheduled jobs; the saved jobs were left untouched";
        fn rows<T: serde::de::DeserializeOwned>(saved: &db::Document, wanted: &str) -> Result<Vec<T>> {
            saved.records.iter().filter(|(kind, ..)| kind == wanted)
                .map(|(.., body)| serde_json::from_str(body)).collect::<serde_json::Result<_>>().context(DAMAGED)
        }
        Ok(Self { jobs: rows(saved, "job")?, runs: rows(saved, "run")?, inbox: rows(saved, "inbox")?, extra: serde_json::from_str(&saved.body).context(DAMAGED)? })
    }
    fn to_saved(&self) -> Result<db::Document> {
        let mut records = Vec::with_capacity(self.jobs.len() + self.runs.len() + self.inbox.len());
        for job in &self.jobs {
            records.push(("job".to_owned(), job.id.clone(), serde_json::to_string(job)?));
        }
        for run in &self.runs {
            records.push(("run".to_owned(), run.id.clone(), serde_json::to_string(run)?));
        }
        for item in &self.inbox {
            records.push(("inbox".to_owned(), item.id.clone(), serde_json::to_string(item)?));
        }
        Ok(db::Document { body: serde_json::to_string(&self.extra)?, records })
    }
}
fn read(profile: &Path) -> Result<Option<Document>> {
    let load = || -> Result<Option<Document>> {
        let Some(mut db) = db::open_existing(profile)? else { return Ok(None) };
        db::read_document(&mut db, DOCUMENT)?.as_ref().map(Document::from_saved).transpose()
    };
    if let Some(document) = load()? {
        return Ok(Some(document));
    }
    match read_legacy(&profile.join("cron"))? {
        Some(document) => Ok(Some(document)),
        // It may have moved into the database in between.
        None => load(),
    }
}
fn read_legacy(root: &Path) -> Result<Option<Document>> {
    let path = root.join(LEGACY);
    let file = match File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure!(
        !fs::symlink_metadata(&path)?.file_type().is_symlink() && file.metadata()?.is_file(),
        "Scheduled jobs file must not be a symbolic link"
    );
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_BYTES,
        "Scheduled jobs file is too large"
    );
    serde_json::from_slice(&bytes)
        .context("Could not read scheduled jobs; the existing file was left untouched")
        .map(Some)
}
/// Routines and their runs as a backup keeps them.
pub fn export(profile: &Path) -> Result<Option<Vec<u8>>> {
    Ok(read(profile)?.map(|document| serde_json::to_vec_pretty(&document)).transpose()?)
}
static NEXT: AtomicU64 = AtomicU64::new(1);
fn id() -> String {
    format!(
        "{:016x}{:08x}{:08x}",
        Utc::now().timestamp_nanos_opt().unwrap_or_default() as u64,
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}
fn private_dir(path: &Path) -> Result<()> {
    if let Ok(metadata) = fs::symlink_metadata(path) {
        ensure!(
            !metadata.file_type().is_symlink() && metadata.is_dir(),
            "Scheduler directory is not a regular directory"
        );
    }
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}
fn lock_file(path: &Path) -> Result<File> {
    if let Ok(metadata) = fs::symlink_metadata(path) {
        ensure!(
            !metadata.file_type().is_symlink() && metadata.is_file(),
            "Scheduler lock must be a regular file"
        );
    }
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    Ok(options.open(path)?)
}
impl Store {

    pub fn open(profile_root: &Path) -> Result<Self> {
        Self::open_mode(profile_root, false, false)
    }
    /// Open an editor without acquiring the runner lock or recovering claims.
    pub fn open_view(profile_root: &Path) -> Result<Self> {
        Self::open_mode(profile_root, false, true)
    }
    /// Acquire the runner lock and adopt durable gateway claims for reconciliation.
    pub fn open_gateway(profile_root: &Path) -> Result<Self> {
        let store = Self::open_mode(profile_root, true, false)?;
        ensure!(store.owns_scheduler(), "Another process owns this profile's scheduler");
        Ok(store)
    }
    fn open_mode(profile_root: &Path, gateway: bool, view: bool) -> Result<Self> {
        let profile = profile_root.canonicalize().context("Could not open profile directory")?;
        let root = profile.join("cron");
        private_dir(&root)?;
        private_dir(&root.join("runs"))?;
        let lock = if view { None } else {
            let lock = lock_file(&root.join(".runner.lock"))?;
            match lock.try_lock_exclusive() {
                Ok(()) => Some(lock),
                Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => None,
                Err(error) => return Err(error).context("Could not acquire the scheduler lock"),
            }
        };
        let store = Self { root, profile, owner: Arc::new(Owner { id: id(), lock }), gateway };
        if store.owns_scheduler() {
            store.transaction(|document| {
                recover(document, Utc::now(), gateway);
                if gateway {
                    for run in &mut document.runs {
                        if (run.status.live() || run.has_pending_delivery()) && run.gateway_job.is_some() {
                            run.owner = store.owner.id.clone();
                        }
                    }
                }
                Ok(())
            })?;
        }
        Ok(store)
    }
    /// Gateway claims retain their original definition across owner restarts.
    pub fn gateway_claims(&self) -> Result<Vec<Claim>> {
        ensure!(self.gateway && self.owns_scheduler(), "Gateway scheduler does not own this profile");
        Ok(self.read()?.runs.into_iter().filter_map(|run| {
            if !(run.status.live() || run.has_pending_delivery()) || run.owner != self.owner.id { return None; }
            run.gateway_job.as_ref().map(|job| Claim { job: (**job).clone(), run: run.clone() })
        }).collect())
    }
    pub fn bind_gateway_session(&self, run_id: &str, session_id: &str) -> Result<()> {
        self.bind_gateway_chat(run_id, session_id, |run| &mut run.gateway_session)
    }

    pub fn bind_gateway_routine(&self, run_id: &str, session_id: &str) -> Result<()> {
        self.bind_gateway_chat(run_id, session_id, |run| &mut run.gateway_routine_session)
    }

    fn bind_gateway_chat(
        &self,
        run_id: &str,
        session_id: &str,
        binding: impl FnOnce(&mut Run) -> &mut Option<String>,
    ) -> Result<()> {
        ensure!(self.gateway && self.owns_scheduler(), "Gateway scheduler does not own this profile");
        self.transaction(|document| {
            let run = document.runs.iter_mut().find(|run| run.id == run_id).context("Run no longer exists")?;
            ensure!(run.status.live() && run.owner == self.owner.id && run.gateway_job.is_some(), "Run claim is stale");
            let target = binding(run);
            if let Some(existing) = target {
                ensure!(existing == session_id, "Run is already bound to another session");
            } else {
                *target = Some(session_id.to_owned());
            }
            Ok(())
        })
    }
    pub fn profile_root(&self) -> &Path {
        &self.profile
    }
    pub fn owns_scheduler(&self) -> bool {
        self.owner.lock.is_some()
    }
    fn transaction<T>(&self, operation: impl FnOnce(&mut Document) -> Result<T>) -> Result<T> {
        let lock = lock_file(&self.root.join(".jobs.lock"))?;
        lock.lock_exclusive()?;
        let mut db = db::open(&self.profile)?;
        let saved = db::read_document(&mut db, DOCUMENT)?;
        let mut document = match &saved {
            Some(saved) => Document::from_saved(saved)?,
            None => read_legacy(&self.root)?.unwrap_or_default(),
        };
        let previously_live: HashSet<_> = document.runs.iter()
            .filter(|run| run.status.live())
            .map(|run| run.id.clone()).collect();
        let previously_active: HashSet<_> = document.runs.iter()
            .filter(|run| run.status.live() || run.has_pending_delivery())
            .map(|run| run.id.clone()).collect();
        let previously_inbox: HashSet<_> = document.inbox.iter()
            .map(|item| item.id.clone()).collect();
        let value = operation(&mut document)?;
        ensure!(
            document.jobs.len() <= MAX_JOBS && document.runs.len() <= MAX_RUNS + 32,
            "Scheduler store exceeds its limit"
        );
        // An Inbox-bound run reserves room for both records while live. Finishing its
        // output then frees the completion allowance even before the Inbox item is added.
        let reserved: usize = document.runs.iter().map(|run| {
            if run.status.live() {
                let inbox = run.gateway_job.as_ref().is_some_and(|job| job.delivers_to_inbox());
                RUN_COMPLETION_RESERVE * (1 + usize::from(inbox))
            } else if let Some(delivery) = &run.delivery && delivery.status == DeliveryStatus::Pending {
                if delivery.route == "inbox" { RUN_COMPLETION_RESERVE } else { 1024 }
            } else {
                0
            }
        }).sum();
        let limit = (MAX_BYTES as usize).saturating_sub(reserved);
        let mut next = document.to_saved()?;
        let inbox_read_state: HashMap<_, _> = document.inbox.iter()
            .map(|item| (item.id.as_str(), inbox_read_state_bytes(item))).collect();
        let read_state_bytes: usize = inbox_read_state.values().sum();
        let mut excess = saved_size(&next).saturating_sub(read_state_bytes).saturating_sub(limit);
        if excess > 0 {
            let runs: HashMap<_, _> = document.runs.iter().map(|run| (run.id.as_str(), run)).collect();
            next.records.retain(|(kind, id, body)| {
                if excess == 0 || kind != "run" { return true; }
                let run = runs[id.as_str()];
                if run.status.live() || run.has_pending_delivery() || run.gateway_request_id.is_some() || previously_active.contains(id) { return true; }
                excess = excess.saturating_sub(body.len());
                false
            });
            // Evict older Inbox items before shortening or failing when shared store space is tight.
            next.records.retain(|(kind, id, body)| {
                if excess == 0 || kind != "inbox" || !previously_inbox.contains(id) { return true; }
                let output_bytes = body.len().saturating_sub(inbox_read_state[id.as_str()]);
                excess = excess.saturating_sub(output_bytes);
                false
            });
            // Preserve an acknowledged keyed result. Only the result currently being committed
            // may be shortened when old history cannot be evicted.
            let inbox_by_id: HashMap<_, _> = document.inbox.iter().map(|item| (item.id.as_str(), item)).collect();
            for (kind, id, body) in &mut next.records {
                if excess == 0 { break; }
                if kind == "inbox" && !previously_inbox.contains(id) {
                    if let Some(item) = inbox_by_id.get(id.as_str())
                        && item.output.len() > 4096
                    {
                        const SHORTENED: &str = "… (output shortened)";
                        const KEEP: usize = 4096 - SHORTENED.len() - 2; // JSON escapes the newline using two bytes.
                        let mut compact = (*item).clone();
                        compact.output = format!("{}\n{SHORTENED}", &item.output[..item.output.floor_char_boundary(KEEP)]);
                        let encoded = serde_json::to_string(&compact)?;
                        excess = excess.saturating_sub(body.len().saturating_sub(encoded.len()));
                        *body = encoded;
                    }
                    continue;
                }
                // A live run that completes in this transaction keeps the existing bounded
                // completion behavior, even if it gained a Pending publication receipt. A
                // receipt that was already pending is immutable until it is recorded.
                if kind != "run" || !previously_live.contains(id) { continue; }
                let run = runs[id.as_str()];
                if run.status.live() || run.output.is_empty() { continue; }
                let mut compact = run.clone();
                let keep = run.output.len().min(4096);
                compact.output = format!("{}\n… (output shortened)", &run.output[..run.output.floor_char_boundary(keep)]);
                let encoded = serde_json::to_string(&compact)?;
                if encoded.len() < body.len() {
                    excess = excess.saturating_sub(body.len() - encoded.len());
                    *body = encoded;
                }
            }
            ensure!(excess == 0, "Scheduled jobs store is full; remove older run records first");
        }
        db::write_document(&mut db, DOCUMENT, saved.as_ref(), &next).context("Could not save scheduled jobs")?;
        if saved.is_none() {
            db::retire(&self.root.join(LEGACY));
        }
        Ok(value)
    }
    fn read(&self) -> Result<Document> {
        Ok(read(&self.profile)?.unwrap_or_default())
    }
    pub fn jobs(&self) -> Result<Vec<Job>> {
        let document = self.read()?;
        let mut jobs = document.jobs;
        for job in &mut jobs {
            if document
                .runs
                .iter()
                .any(|run| run.job_id == job.id && run.status.live())
            {
                job.state = "running".into();
            }
        }
        Ok(jobs)
    }
    /// Runs claimed or running now, whoever owns them.
    pub fn live_runs(&self) -> Result<Vec<Run>> {
        Ok(self.read()?.runs.into_iter().filter(|run| run.status.live()).collect())
    }
    /// Saved run history for every routine, newest first.
    pub fn all_runs(&self) -> Result<Vec<Run>> {
        let mut runs = self.read()?.runs;
        runs.reverse();
        Ok(runs)
    }
    pub fn runs(&self, job_id: &str) -> Result<Vec<Run>> {
        Ok(self.all_runs()?.into_iter().filter(|run| run.job_id == job_id).collect())
    }
    pub fn create(&self, draft: Draft, now: DateTime<Utc>) -> Result<Job> {
        let job = build(draft, now, None)?;
        self.transaction(|document| {
            ensure!(document.jobs.len() < MAX_JOBS, "Too many scheduled jobs");
            document.jobs.push(job.clone());
            Ok(job)
        })
    }
    pub fn update(&self, id: &str, draft: Draft, now: DateTime<Utc>) -> Result<Job> {
        self.transaction(|document| {
            let job = document
                .jobs
                .iter_mut()
                .find(|job| job.id == id)
                .context("Scheduled job not found")?;
            *job = build(draft, now, Some(job))?;
            drafts::went_live(job);
            let updated = job.clone();
            external::revoke(document, id)?;
            Ok(updated)
        })
    }
    pub fn pause(&self, id: &str, now: DateTime<Utc>) -> Result<()> {
        self.transaction(|document| {
            let job = find(document, id)?;
            job.enabled = false;
            job.state = "paused".into();
            job.paused_at = Some(stamp(now));
            job.next_run_at = None;
            external::revoke(document, id)
        })
    }
    pub fn resume(&self, id: &str, now: DateTime<Utc>) -> Result<()> {
        self.transaction(|document| {
            let job = find(document, id)?;
            ensure!(!job.import_review_pending(), "Review and activate the imported routine first");
            // Resuming a job that is already running on schedule keeps its next run.
            if job.enabled && job.next_run_at.is_some() {
                return Ok(());
            }
            ensure!(
                !exhausted(job),
                "Repeat limit reached; use Trigger now for an extra run"
            );
            let next = first(&job.schedule, now, job.timezone())?
                .context("This one-shot has completed; use Trigger now for an extra run")?;
            job.enabled = true;
            job.state = "scheduled".into();
            job.paused_at = None;
            job.next_run_at = Some(stamp(next));
            drafts::went_live(job);
            Ok(())
        })
    }
    pub fn remove(&self, id: &str) -> Result<()> {
        self.transaction(|document| {
            ensure!(
                document.jobs.iter().any(|job| job.id == id),
                "Scheduled job not found"
            );
            drafts::retire(document, id);
            document.jobs.retain(|job| job.id != id);
            external::revoke(document, id)?;
            for run in &mut document.runs {
                if run.job_id == id && run.status.live() {
                    run.cancel_requested = true;
                }
            }
            Ok(())
        })
    }
    pub fn cancel(&self, run_id: &str) -> Result<()> {
        self.transaction(|document| {
            let run = document
                .runs
                .iter_mut()
                .find(|run| run.id == run_id)
                .context("Run not found")?;
            if run.status.live() {
                run.cancel_requested = true;
            }
            Ok(())
        })
    }
    pub fn cancellation_requested(&self, run_id: &str) -> Result<bool> {
        Ok(self
            .read()?
            .runs
            .iter()
            .find(|run| run.id == run_id)
            .is_none_or(|run| run.cancel_requested))
    }
    /// When the next enabled job is due.
    pub fn next_due_after(&self, now: DateTime<Utc>) -> Result<Option<DateTime<Utc>>> {
        Ok(self.read()?.jobs.iter().filter(|job| job.enabled)
            .filter_map(|job| job.next_run_at.as_deref().and_then(|value| instant(value).ok())).filter(|at| *at > now).min())
    }
    pub fn claim_due(&self, now: DateTime<Utc>) -> Result<Vec<Claim>> {
        self.claim_due_matching(now, |_| true)
    }
    /// Claim only the due jobs `eligible` accepts: without a usable model, script-only jobs still run.
    pub fn claim_due_matching(&self, now: DateTime<Utc>, eligible: impl Fn(&Job) -> bool) -> Result<Vec<Claim>> {
        if !self.owns_scheduler() {
            return Ok(Vec::new());
        }
        let snapshot = self.read()?;
        if !snapshot.jobs.iter().any(|job| {
            job.enabled
                && job
                    .next_run_at
                    .as_deref()
                    .and_then(|value| instant(value).ok())
                    .is_some_and(|at| at <= now)
        }) {
            return Ok(Vec::new());
        }
        self.transaction(|document| {
            let mut claims = Vec::new();
            let already_running = document.runs.iter().filter(|run| run.status.live() || run.has_pending_delivery()).count();
            // Longest-waiting first: in creation order, two jobs that overrun their intervals would
            // take both slots every time and starve a later job.
            let mut order: Vec<usize> = (0..document.jobs.len()).collect();
            order.sort_by_key(|&index| document.jobs[index].next_run_at.as_deref().and_then(|value| instant(value).ok()));
            for index in order {
                if claims.len() + already_running >= 2 {
                    break;
                }
                let job = &document.jobs[index];
                if !eligible(job) {
                    continue;
                }
                if !job.enabled
                    || job.paused_at.is_some()
                    || exhausted(job)
                    || document
                        .runs
                        .iter()
                        .any(|run| run.job_id == job.id && (run.status.live() || run.has_pending_delivery()))
                {
                    continue;
                }
                let Some(at) = job
                    .next_run_at
                    .as_deref()
                    .and_then(|value| instant(value).ok())
                else {
                    continue;
                };
                if at > now {
                    continue;
                }
                let lateness = (now - at).num_seconds();
                let grace = occurrence_grace(job, at)?;
                if lateness > grace && (job.grace_minutes == Some(0) || job.catch_up != Some(true))
                {
                    let job = &mut document.jobs[index];
                    job.last_status = Some("skipped".into());
                    job.last_error =
                        Some("Missed occurrence was outside the catch-up window".into());
                    job.next_run_at = job.schedule.next_after(now, job.timezone())?.map(stamp);
                    if job.schedule.is_once() {
                        job.enabled = false;
                        job.state = "completed".into();
                    }
                    continue;
                }
                let claim = claim(document, index, false, now, &self.owner.id, &self.root, self.gateway, None)?;
                claims.push(claim);
            }
            prune(document);
            Ok(claims)
        })
    }
    pub fn claim_now(&self, id: &str, now: DateTime<Utc>) -> Result<Claim> {
        ensure!(
            self.owns_scheduler(),
            "Another window owns this profile's scheduler"
        );
        self.transaction(|document| {
            let index = document
                .jobs
                .iter()
                .position(|job| job.id == id)
                .context("Scheduled job not found")?;
            ensure!(
                !document
                    .runs
                    .iter()
                    .any(|run| run.job_id == id && (run.status.live() || run.has_pending_delivery())),
                "This job already has a running occurrence"
            );
            let claim = claim(document, index, true, now, &self.owner.id, &self.root, self.gateway, None)?;
            prune(document);
            Ok(claim)
        })
    }
    /// A manual trigger may be retried with the same request identity.
    pub fn claim_gateway_now(&self, job_id: &str, request_id: &str, now: DateTime<Utc>) -> Result<Claim> {
        self.claim_gateway_now_with_extra(job_id, request_id, now, None)
    }
    /// Admit one firing under the caller's request identity, optionally
    /// with a per-fire `extra_prompt` (upstream `cron.submit`): the extra
    /// text is appended to the claimed run's frozen prompt for this fire
    /// only, never to the job definition, and recorded on the run so a
    /// later identity `cron.recover` can refuse a mismatched extra. A
    /// retry with the same request identity returns the original claim
    /// unchanged, extra included.
    pub fn claim_gateway_now_with_extra(&self, job_id: &str, request_id: &str, now: DateTime<Utc>, extra_prompt: Option<&str>) -> Result<Claim> {
        ensure!(self.gateway && self.owns_scheduler(), "Gateway scheduler does not own this profile");
        ensure!(!request_id.is_empty() && request_id.len() <= 200, "Invalid trigger identity");
        let extra_prompt = extra_prompt.filter(|extra| !extra.trim().is_empty());
        self.transaction(|document| {
            if let Some(run) = document.runs.iter().find(|run| run.gateway_request_id.as_deref() == Some(request_id)) {
                ensure!(run.job_id == job_id, "Trigger identity was used for another job");
                let job = run.gateway_job.as_ref().context("Trigger has no frozen job")?;
                return Ok(Claim { job: (**job).clone(), run: run.clone() });
            }
            let index = document.jobs.iter().position(|job| job.id == job_id).context("Scheduled job not found")?;
            ensure!(
                !document.runs.iter().any(|run| run.job_id == job_id && (run.status.live() || run.has_pending_delivery())),
                "This job already has a running occurrence"
            );
            let mut claim = claim(document, index, true, now, &self.owner.id, &self.root, true, Some(request_id))?;
            if let Some(extra) = extra_prompt {
                claim.job.prompt = append_extra_prompt(&claim.job.prompt, extra);
                claim.run.gateway_extra_prompt = Some(extra.to_owned());
                if let Some(run) = document.runs.iter_mut().find(|run| run.id == claim.run.id) {
                    run.gateway_extra_prompt = Some(extra.to_owned());
                    if let Some(job) = run.gateway_job.as_mut() {
                        job.prompt = append_extra_prompt(&job.prompt, extra);
                    }
                }
            }
            prune(document);
            Ok(claim)
        })
    }
    pub fn begin(&self, claim: &Claim, now: DateTime<Utc>) -> Result<()> {
        self.transaction(|document| {
            let run = document
                .runs
                .iter_mut()
                .find(|run| run.id == claim.run.id)
                .context("Run no longer exists")?;
            ensure!(
                run.owner == self.owner.id && run.status == RunStatus::Claimed,
                "Run claim is stale"
            );
            ensure!(!run.cancel_requested, "Run was cancelled before starting");
            run.status = RunStatus::Running;
            run.started_at = Some(stamp(now));
            Ok(())
        })
    }
    pub fn finish(&self, claim: &Claim, outcome: Outcome, now: DateTime<Utc>) -> Result<()> {
        self.transaction(|document| finish(document, &self.owner.id, claim, outcome, None, now))
    }
    /// Save successful gateway output and the frozen channel publication checkpoint together.
    pub fn finish_gateway_output(&self, claim: &Claim, output: String, now: DateTime<Utc>) -> Result<()> {
        self.finish_gateway_run_output(claim, output, None, now)
    }

    /// Save output with a publication already attempted by the gateway.
    pub fn finish_gateway_publication(
        &self,
        claim: &Claim,
        output: String,
        delivery: RunDelivery,
        now: DateTime<Utc>,
    ) -> Result<()> {
        validate_gateway_delivery(delivery.status, delivery.intent_id.as_deref())?;
        self.finish_gateway_run_output(claim, output, Some(delivery), now)
    }

    fn finish_gateway_run_output(
        &self,
        claim: &Claim,
        output: String,
        publication: Option<RunDelivery>,
        now: DateTime<Utc>,
    ) -> Result<()> {
        ensure!(self.gateway && self.owns_scheduler(), "Gateway scheduler does not own this profile");
        self.transaction(|document| {
            let run = document.runs.iter().find(|run| run.id == claim.run.id)
                .context("Run no longer exists")?;
            let deliver = &run.gateway_job.as_ref()
                .context("Run has no frozen gateway job")?
                .deliver;
            let route = publication_route(deliver);
            let delivery = match publication {
                Some(delivery) => {
                    ensure!(route == Some(delivery.route.as_str()), "Publication route differs from the frozen job");
                    Some(delivery)
                }
                None => route.map(|route| RunDelivery {
                    route: route.to_owned(),
                    status: DeliveryStatus::Pending,
                    intent_id: None,
                }),
            };
            finish(document, &self.owner.id, claim, Outcome::Completed { output }, delivery, now)
        })
    }
    /// Atomically finish an inbox-bound gateway run and publish its single durable Inbox item.
    pub fn finish_gateway_inbox(&self, claim: &Claim, output: String, now: DateTime<Utc>) -> Result<InboxItem> {
        ensure!(self.gateway && self.owns_scheduler(), "Gateway scheduler does not own this profile");
        self.transaction(|document| {
            let run = document.runs.iter().find(|run| run.id == claim.run.id).context("Run no longer exists")?;
            let frozen = run.gateway_job.as_ref().context("Run has no frozen gateway job")?.clone();
            ensure!(frozen.delivers_to_inbox(), "Publication route is not the profile Inbox");
            let session_id = run.gateway_session.clone();
            let routine_session_id = run.gateway_routine_session.clone();
            let item = upsert_inbox_item(
                &mut document.inbox,
                &claim.run.id,
                &frozen,
                session_id,
                routine_session_id,
                &output,
                now,
            );
            let delivery = RunDelivery {
                route: "inbox".into(),
                status: DeliveryStatus::Delivered,
                intent_id: Some(item.id.clone()),
            };
            finish(document, &self.owner.id, claim, Outcome::Completed { output }, Some(delivery), now)?;
            Ok(item)
        })
    }
    /// Publish a completed run whose Inbox delivery was still `Pending` (for example after a crash
    /// between committing run output and publication). Idempotent by `run_id`.
    pub fn publish_inbox_delivery(&self, run_id: &str, now: DateTime<Utc>) -> Result<InboxItem> {
        ensure!(self.gateway && self.owns_scheduler(), "Gateway scheduler does not own this profile");
        self.transaction(|document| {
            let run = document.runs.iter_mut().find(|run| run.id == run_id).context("Run no longer exists")?;
            ensure!(run.owner == self.owner.id && run.gateway_job.is_some(), "Run owner changed");
            ensure!(run.status == RunStatus::Completed && !run.output.trim().is_empty(), "Run has no successful output");
            let frozen = run.gateway_job.as_ref().expect("checked above").clone();
            ensure!(frozen.delivers_to_inbox(), "Run does not target the profile Inbox");
            let item = upsert_inbox_item(
                &mut document.inbox,
                &run.id,
                &frozen,
                run.gateway_session.clone(),
                run.gateway_routine_session.clone(),
                &run.output,
                now,
            );
            let delivery = run.delivery.as_mut().context("Run has no pending delivery")?;
            ensure!(delivery.route == "inbox", "Run delivery route is not inbox");
            delivery.status = DeliveryStatus::Delivered;
            delivery.intent_id = Some(item.id.clone());
            Ok(item)
        })
    }
    /// List durable Inbox items newest-first up to `limit`, alongside the total unread count.
    pub fn inbox_items(&self, limit: usize) -> Result<(Vec<InboxItem>, usize)> {
        let page = self.inbox_page(limit, 0)?;
        Ok((page.items, page.unread_count))
    }
    /// Read the retained local Inbox once so a desktop window spanning pages stays consistent.
    pub fn inbox_snapshot(&self) -> Result<InboxPage> {
        let mut items = self.read()?.inbox;
        items.sort_by(|a, b| b.delivered_at.cmp(&a.delivered_at).then_with(|| b.id.cmp(&a.id)));
        let total_count = items.len();
        let unread_count = items.iter().filter(|item| item.unread).count();
        Ok(InboxPage { items, unread_count, total_count, offset: 0, next_offset: None })
    }
    /// List a paginated slice of durable Inbox items newest-first so every retained item is reachable.
    pub fn inbox_page(&self, limit: usize, offset: usize) -> Result<InboxPage> {
        let mut page = self.inbox_snapshot()?;
        page.offset = offset.min(page.total_count);
        page.items = page.items.into_iter().skip(page.offset).take(limit.clamp(1, INBOX_LIST_MAX)).collect();
        let end = page.offset + page.items.len();
        page.next_offset = (end < page.total_count).then_some(end);
        Ok(page)
    }
    /// Mark an Inbox item read or unread by item/run ID or its run's session ID.
    /// Returns `Ok(None)` when the item does not exist in this profile's Inbox.
    pub fn set_inbox_read(&self, id: &str, read: bool, now: DateTime<Utc>) -> Result<Option<InboxItem>> {
        self.transaction(|document| {
            let Some(item) = document.inbox.iter_mut().find(|item| {
                item.id == id
                    || item.run_id == id
                    || item.session_id.as_deref() == Some(id)
            }) else {
                return Ok(None);
            };
            item.unread = !read;
            item.read_at = read.then(|| stamp(now));
            Ok(Some(item.clone()))
        })
    }
    /// Record the one durable outcome of a pending gateway publication.
    pub fn record_gateway_delivery(&self, run_id: &str, status: DeliveryStatus, intent_id: Option<String>) -> Result<()> {
        ensure!(self.gateway && self.owns_scheduler(), "Gateway scheduler does not own this profile");
        validate_gateway_delivery(status, intent_id.as_deref())?;
        self.transaction(|document| {
            let run = document.runs.iter_mut().find(|run| run.id == run_id).context("Run no longer exists")?;
            ensure!(run.owner == self.owner.id && run.gateway_job.is_some(), "Run owner changed");
            ensure!(run.status == RunStatus::Completed && !run.output.trim().is_empty(), "Run has no successful output");
            let delivery = run.delivery.as_mut().context("Run has no pending delivery")?;
            if delivery.status != DeliveryStatus::Pending {
                ensure!(delivery.status == status && delivery.intent_id == intent_id, "Delivery was already recorded differently");
                return Ok(());
            }
            delivery.status = status;
            delivery.intent_id = intent_id;
            Ok(())
        })
    }
}

fn publication_route(deliver: &str) -> Option<&str> {
    if deliver.eq_ignore_ascii_case("inbox") {
        Some("inbox")
    } else {
        deliver.strip_prefix("channel:").filter(|route| !route.is_empty())
    }
}

fn upsert_inbox_item(
    inbox: &mut Vec<InboxItem>,
    run_id: &str,
    job: &Job,
    session_id: Option<String>,
    routine_session_id: Option<String>,
    output: &str,
    now: DateTime<Utc>,
) -> InboxItem {
    if let Some(existing) = inbox.iter_mut().find(|item| item.run_id == run_id) {
        if existing.session_id.is_none() {
            existing.session_id = session_id;
        }
        if existing.routine_session_id.is_none() {
            existing.routine_session_id = routine_session_id;
        }
        return existing.clone();
    }
    let job_name = if job.name.trim().is_empty() {
        job.id.clone()
    } else {
        job.name.clone()
    };
    let bounded_output = bounded(output, 262144);
    let preview: String = bounded_output.trim().chars().take(INBOX_PREVIEW_CHARS).collect();
    let item = InboxItem {
        id: run_id.to_owned(),
        run_id: run_id.to_owned(),
        job_id: job.id.clone(),
        job_name,
        session_id,
        routine_session_id,
        delivered_at: stamp(now),
        preview,
        output: bounded_output,
        unread: true,
        read_at: None,
    };
    inbox.push(item.clone());
    retain_inbox_within_budget(inbox, MAX_INBOX, MAX_INBOX_BYTES);
    item
}

fn inbox_item_bytes(item: &InboxItem) -> usize {
    [
        item.id.len(),
        item.run_id.len(),
        item.job_id.len(),
        item.job_name.len(),
        item.session_id.as_ref().map_or(0, String::len),
        item.routine_session_id.as_ref().map_or(0, String::len),
        item.delivered_at.len(),
        item.preview.len(),
        item.output.len(),
        128,
    ].into_iter().sum()
}

/// Allow bounded read receipts in addition to the result budget so opening a retained item does
/// not evict history. The JSON field and the extra byte in false are included in the allowance.
fn inbox_read_state_bytes(item: &InboxItem) -> usize {
    let timestamp = item.read_at.as_ref().map_or(0, |time| time.len() + ",\"read_at\":\"\"".len());
    (usize::from(!item.unread) + timestamp).min(64)
}

fn retain_inbox_within_budget(inbox: &mut Vec<InboxItem>, max_items: usize, max_bytes: usize) {
    let drop_count = inbox.len().saturating_sub(max_items);
    inbox.drain(..drop_count);
    let mut total: usize = inbox.iter().map(inbox_item_bytes).sum();
    while inbox.len() > 1 && total > max_bytes {
        total = total.saturating_sub(inbox_item_bytes(&inbox.remove(0)));
    }
}

fn validate_gateway_delivery(status: DeliveryStatus, intent_id: Option<&str>) -> Result<()> {
    match status {
        DeliveryStatus::Queued | DeliveryStatus::Delivered | DeliveryStatus::Held => ensure!(
            intent_id.is_some_and(|id| !id.is_empty()),
            "Queued, delivered, or held delivery needs an intent ID"
        ),
        DeliveryStatus::MissingRoute => ensure!(intent_id.is_none(), "Missing route has no delivery intent"),
        DeliveryStatus::Pending => anyhow::bail!("Pending delivery is not a recorded publication"),
    }
    Ok(())
}

fn finish(
    document: &mut Document,
    owner: &str,
    claim: &Claim,
    outcome: Outcome,
    delivery: Option<RunDelivery>,
    now: DateTime<Utc>,
) -> Result<()> {
    let (runs, jobs) = (&mut document.runs, &mut document.jobs);
    let run = runs.iter_mut().find(|run| run.id == claim.run.id).context("Run no longer exists")?;
    ensure!(run.owner == owner, "Run owner changed");
    if !run.status.live() {
        return Ok(());
    }
    run.finished_at = Some(stamp(now));
    match outcome {
        Outcome::Completed { output } => {
            run.status = RunStatus::Completed;
            run.output = bounded(&output, 262144);
            run.error = None;
            if !run.output.trim().is_empty() {
                run.delivery = delivery;
            }
        }
        Outcome::Failed { error } => {
            run.status = RunStatus::Failed;
            run.error = Some(bounded(&error, 4096));
        }
        Outcome::Cancelled { reason } => {
            run.status = RunStatus::Cancelled;
            run.error = Some(bounded(&reason, 4096));
        }
    }
    if let Some(job) = jobs.iter_mut().find(|job| job.id == run.job_id) {
        settle(job, run, now);
    }
    Ok(())
}
fn saved_size(saved: &db::Document) -> usize {
    saved.body.len() + saved.records.iter().map(|(.., body)| body.len()).sum::<usize>()
}

fn bounded(value: &str, max: usize) -> String {
    value.chars().take(max).collect()
}
fn find<'a>(document: &'a mut Document, id: &str) -> Result<&'a mut Job> {
    document
        .jobs
        .iter_mut()
        .find(|job| job.id == id)
        .context("Scheduled job not found")
}
fn exhausted(job: &Job) -> bool {
    job.repeat
        .times
        .is_some_and(|times| times > 0 && job.repeat.completed >= times)
}
fn first(schedule: &Schedule, now: DateTime<Utc>, zone: &str) -> Result<Option<DateTime<Utc>>> {
    if let Schedule::Once { run_at, .. } = schedule {
        let at = instant(run_at)?;
        ensure!(
            (now - at).num_seconds() <= 120,
            "One-shot time is in the past"
        );
        Ok(Some(at))
    } else {
        schedule.next_after(now, zone)
    }
}
fn build(mut draft: Draft, now: DateTime<Utc>, previous: Option<&Job>) -> Result<Job> {
    let (script, monitor) = (draft.script.trim().to_owned(), draft.monitor.trim().to_owned());
    ensure!(
        (draft.no_agent || !draft.prompt.trim().is_empty()) && draft.prompt.len() <= 65536,
        "Prompt is required (maximum 64 KiB)"
    );
    ensure!(!draft.no_agent || !script.is_empty(), "A script-only job needs a script");
    ensure!(script.len() <= 1024 && monitor.len() <= 2048, "The script or monitor is too long");
    if previous.is_some_and(Job::import_review_pending) {
        ensure!(draft.paused && script.is_empty() && monitor.is_empty() && !draft.no_agent,
            "Keep the import paused and free of scripts until it is reviewed");
    }
    let mut extra = previous.map_or_else(BTreeMap::new, |job| job.extra.clone());
    // An explicit empty list distinguishes a new scratch job from an old briefing.
    extra.insert("required_skills".into(), serde_json::json!(draft.required_skills));
    let web = monitor.starts_with("http://") || monitor.starts_with("https://");
    for (name, value) in [
        ("script", script.as_str()),
        ("monitor_script", if web { "" } else { &monitor }),
        ("monitor_url", if web { &monitor } else { "" }),
    ] {
        match value.is_empty() {
            true => extra.remove(name),
            false => extra.insert(name.into(), value.into()),
        };
    }
    match draft.no_agent {
        true => extra.insert("no_agent".into(), true.into()),
        false => extra.remove("no_agent"),
    };
    ensure!(draft.name.len() <= 240, "Name is too long");
    ensure!(
        draft.model.as_ref().is_none_or(|model| model.len() <= 256),
        "Model ID is too long"
    );
    let channel = draft.deliver.strip_prefix("channel:route-")
        .is_some_and(|id| id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit()));
    ensure!(
        draft.deliver == "local" || draft.deliver == "inbox" || channel,
        "Choose local delivery, inbox delivery, or a gateway channel route"
    );
    ensure!(
        draft.grace_minutes.is_none_or(|minutes| minutes <= 1440),
        "Catch-up grace must be between 0 and 1440 minutes"
    );
    schedule::zone(&draft.timezone)?;
    let schedule = Schedule::parse(&draft.schedule, now, &draft.timezone)?;
    let workdir = draft
        .workdir
        .map(|path| path.canonicalize())
        .transpose()
        .context("Working directory does not exist")?;
    if let Some(path) = &workdir {
        ensure!(path.is_dir(), "Working directory must be a folder");
    }
    let times = draft
        .repeat
        .filter(|times| *times > 0)
        .or_else(|| schedule.is_once().then_some(1));
    // A one-shot names an absolute instant, so its timezone alone does not move it.
    let changed = previous.is_none_or(|job| {
        !same_timing(&job.schedule, &schedule) || (!schedule.is_once() && job.timezone() != draft.timezone)
    });
    // A one-shot given a new time is a new occurrence, so its single run is owed again, and a
    // one-shot made recurring starts counting afresh: its single run was the one-shot's.
    let completed = previous
        .filter(|job| !(schedule.is_once() && !same_timing(&job.schedule, &schedule)))
        .filter(|job| !(job.schedule.is_once() && !schedule.is_once()))
        .map_or(0, |job| job.repeat.completed);
    // An unchanged schedule keeps its next run. A recurring one without one (a paused job being
    // enabled, or a finished one given more repeats) is owed its next occurrence; an unchanged
    // one-shot that has run stays finished.
    let kept = previous.filter(|_| !changed).map(|job| job.next_run_at.clone());
    let next = match kept {
        _ if draft.paused => None,
        Some(Some(next)) => Some(next),
        Some(None) if schedule.is_once() => None,
        _ => first(&schedule, now, &draft.timezone)?.map(stamp),
    };
    let name = if draft.name.trim().is_empty() {
        let source = if draft.prompt.trim().is_empty() { &script } else { &draft.prompt };
        source.chars().take(50).collect()
    } else {
        draft.name.trim().into()
    };
    if draft
        .model
        .as_ref()
        .is_some_and(|model| model.trim().is_empty())
    {
        draft.model = None;
    }
    if draft.model.is_none() {
        draft.provider = None;
    }
    let mut job = Job {
        id: previous.map_or_else(id, |job| job.id.clone()),
        name,
        prompt: draft.prompt.trim().into(),
        schedule,
        repeat: Repeat { times, completed },
        enabled: !draft.paused,
        state: if draft.paused { "paused" } else { "scheduled" }.into(),
        timezone: Some(draft.timezone),
        grace_minutes: draft.grace_minutes,
        catch_up: draft.catch_up,
        deliver: draft.deliver,
        workdir,
        model: draft.model,
        provider: draft.provider,
        created_at: previous.map_or_else(|| stamp(now), |job| job.created_at.clone()),
        next_run_at: next,
        last_run_at: previous.and_then(|job| job.last_run_at.clone()),
        last_status: previous.and_then(|job| job.last_status.clone()),
        last_error: previous.and_then(|job| job.last_error.clone()),
        paused_at: draft.paused.then(|| stamp(now)),
        definition_revision: previous.map_or(1, |job| job.definition_revision + 1),
        extra,
    };
    // An enabled job with nowhere to run next has finished: a one-shot skipped outside its
    // catch-up window keeps no count, and renaming it must not leave it "scheduled" forever.
    if exhausted(&job) || (job.enabled && job.next_run_at.is_none()) {
        job.enabled = false;
        job.state = "completed".into();
        job.next_run_at = None;
    }
    Ok(job)
}
fn same_timing(a: &Schedule, b: &Schedule) -> bool {
    match (a, b) {
        (Schedule::Once { run_at: a, .. }, Schedule::Once { run_at: b, .. }) => a == b,
        (Schedule::Interval { minutes: a, .. }, Schedule::Interval { minutes: b, .. }) => a == b,
        (Schedule::Cron { expr: a, .. }, Schedule::Cron { expr: b, .. }) => a == b,
        _ => false,
    }
}
fn occurrence_grace(job: &Job, at: DateTime<Utc>) -> Result<i64> {
    if job.grace_minutes == Some(0) {
        return Ok(30);
    }
    if let Some(minutes) = job.grace_minutes {
        return Ok(i64::from(minutes) * 60);
    }
    if job.schedule.is_once() {
        return Ok(120);
    }
    let period = job
        .schedule
        .next_after(at, job.timezone())?
        .map_or(240, |next| (next - at).num_seconds());
    Ok((period / 2).clamp(120, 7200))
}
/// Append a per-fire extra prompt to a job prompt for one claimed run
/// only (the frozen gateway copy, never the job definition).
fn append_extra_prompt(prompt: &str, extra: &str) -> String {
    if prompt.is_empty() {
        extra.to_owned()
    } else {
        format!("{prompt}\n\n{extra}")
    }
}
fn claim(
    document: &mut Document,
    index: usize,
    manual: bool,
    now: DateTime<Utc>,
    owner: &str,
    root: &Path,
    gateway: bool,
    request_id: Option<&str>,
) -> Result<Claim> {
    let job = &mut document.jobs[index];
    ensure!(!job.import_review_pending(), "Review and activate the imported routine first");
    let run_id = id();
    let scheduled_instant = if manual {
        None
    } else {
        job.next_run_at.clone()
    };
    if !manual {
        let next = if let (Some(seconds), Some(at)) = (
            job.schedule.interval_seconds(),
            scheduled_instant.as_deref().and_then(|at| instant(at).ok()),
        ) {
            let steps = ((now - at).num_seconds() / seconds).max(0) + 1;
            Some(at + Duration::seconds(steps * seconds))
        } else {
            job.schedule.next_after(now, job.timezone())?
        };
        job.next_run_at = next.map(stamp);
    }
    let run = Run {
        id: run_id.clone(),
        job_id: job.id.clone(),
        status: RunStatus::Claimed,
        claimed_at: stamp(now),
        started_at: None,
        finished_at: None,
        scheduled_instant,
        manual,
        repeat_counted: false,
        owner: owner.into(),
        definition_revision: job.definition_revision,
        session_dir: root.join("runs").join(&run_id),
        output: String::new(),
        error: None,
        cancel_requested: false,
        gateway_job: gateway.then(|| Box::new(job.clone())),
        gateway_session: None,
        gateway_routine_session: None,
        gateway_request_id: request_id.map(str::to_owned),
        gateway_extra_prompt: None,
        delivery: None,
    };
    let claim = Claim {
        job: job.clone(),
        run: run.clone(),
    };
    external::record_winner(document, &run)?;
    document.runs.push(run);
    Ok(claim)
}
fn settle(job: &mut Job, run: &mut Run, now: DateTime<Utc>) {
    job.last_run_at = Some(stamp(now));
    job.last_status = Some(
        match run.status {
            RunStatus::Completed => "ok",
            RunStatus::Cancelled | RunStatus::Interrupted => "cancelled",
            _ => "error",
        }
        .into(),
    );
    job.last_error = run.error.clone();
    // A run of a definition the user has since edited (a one-shot moved to a new time) must not
    // finish the new occurrence or count against it.
    if job.schedule.is_once() && run.definition_revision != job.definition_revision {
        return;
    }
    if !run.manual && !run.repeat_counted {
        job.repeat.completed = job.repeat.completed.saturating_add(1);
        run.repeat_counted = true;
    }
    if !run.manual && (exhausted(job) || job.schedule.is_once()) {
        job.enabled = false;
        job.next_run_at = None;
        job.state = "completed".into();
    } else if !job.enabled {
        // Paused or finished already says why it is off; a manual extra run changes neither.
    } else {
        job.state = if run.status == RunStatus::Failed {
            "error"
        } else {
            "scheduled"
        }
        .into();
    }
}
fn recover(document: &mut Document, now: DateTime<Utc>, preserve_gateway: bool) {
    for run in &mut document.runs {
        if !run.status.live() || (preserve_gateway && run.gateway_job.is_some()) {
            continue;
        }
        let started = run.status == RunStatus::Running;
        run.status = RunStatus::Interrupted;
        run.finished_at = Some(stamp(now));
        run.error = Some(
            if started {
                "Previous scheduler stopped during execution; this occurrence will not be repeated"
            } else {
                "Previous scheduler stopped before dispatch; pending occurrence restored"
            }
            .into(),
        );
        if let Some(job) = document.jobs.iter_mut().find(|job| job.id == run.job_id) {
            if started {
                settle(job, run, now);
            } else if !run.manual
                && job.enabled
                && job.definition_revision == run.definition_revision
            {
                if let Some(slot) = &run.scheduled_instant {
                    if job.next_run_at.as_ref().is_none_or(|next| slot < next) {
                        job.next_run_at = Some(slot.clone());
                    }
                }
            }
        }
    }
}
fn prune(document: &mut Document) {
    if document.runs.len() > MAX_RUNS {
        let mut remove = document.runs.len() - MAX_RUNS;
        document.runs.retain(|run| {
            // Request identities must remain resolvable; refuse new work when the bounded store is full rather than silently duplicating a retry.
            if remove > 0 && !run.status.live() && !run.has_pending_delivery() && run.gateway_request_id.is_none() {
                remove -= 1;
                false
            } else {
                true
            }
        });
    }
}

#[cfg(test)]
mod gateway_recovery_tests {
    use super::*;

    #[test]
    fn routine_skill_metadata_distinguishes_new_drafts_from_legacy_jobs() {
        let now = Utc::now();
        let [current, previous] = crate::skill_catalog::workspace_ids();
        let draft = Draft { prompt: format!("Write about catalog:{previous}"), ..Default::default() };
        let mut job = build(draft, now, None).unwrap();
        assert!(job.draft().required_skills.is_empty());
        job.extra.remove("required_skills");
        let mut migrated = job.draft();
        assert_eq!(migrated.required_skills, [current]);
        migrated.prompt = "Summarize my day".into();
        let edited = build(migrated, now, Some(&job)).unwrap();
        assert_eq!(edited.draft().required_skills, [current]);
        assert_eq!(edited.prompt, "Summarize my day");
    }

    fn channel() -> String {
        format!("channel:route-{}", "a".repeat(64))
    }

    #[test]
    fn enabling_an_unchanged_schedule_or_adding_repeats_gives_it_a_next_run() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path()).unwrap();
        let now = instant("2026-12-01T10:00:00Z").unwrap();
        let draft = || Draft { prompt: "example".into(), schedule: "every 30 minutes".into(), ..Default::default() };
        let paused = store.create(Draft { paused: true, ..draft() }, now).unwrap();
        let enabled = store.update(&paused.id, draft(), now).unwrap();
        assert_eq!((enabled.state.as_str(), enabled.next_run_at.as_deref()), ("scheduled", Some("2026-12-01T10:30:00Z")));
        let finite = store.create(Draft { repeat: Some(1), ..draft() }, now).unwrap();
        let now = now + Duration::minutes(30);
        let claim = store.claim_due(now).unwrap().into_iter().find(|claim| claim.job.id == finite.id).unwrap();
        store.begin(&claim, now).unwrap();
        store.finish(&claim, Outcome::Completed { output: "done".into() }, now).unwrap();
        let finished = store.jobs().unwrap().into_iter().find(|job| job.id == finite.id).unwrap();
        assert_eq!(finished.state, "completed");
        let more = store.update(&finite.id, Draft { repeat: Some(3), ..finished.draft() }, now).unwrap();
        assert_eq!((more.state.as_str(), more.next_run_at.as_deref()), ("scheduled", Some("2026-12-01T11:00:00Z")));
    }

    #[test]
    fn a_one_shot_made_recurring_has_no_hidden_limit() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(temp.path()).unwrap();
        let now = instant("2026-12-01T10:00:00Z").unwrap();
        let once = || Draft { prompt: "once".into(), schedule: "2026-12-01T12:00:00Z".into(), ..Default::default() };
        let pending = store.create(once(), now).unwrap();
        let recurring = store.update(&pending.id, Draft { schedule: "every 1m".into(), ..pending.draft() }, now).unwrap();
        assert_eq!((recurring.repeat.times, recurring.enabled), (None, true));
        let done = store.create(once(), now).unwrap();
        let now = now + Duration::hours(2);
        let claim = store.claim_due(now).unwrap().into_iter().find(|claim| claim.job.id == done.id).unwrap();
        store.begin(&claim, now).unwrap();
        store.finish(&claim, Outcome::Completed { output: "ran".into() }, now).unwrap();
        let done = store.jobs().unwrap().into_iter().find(|job| job.id == done.id).unwrap();
        assert_eq!(done.repeat.completed, 1);
        let recurring = store.update(&done.id, Draft { schedule: "every 1m".into(), ..done.draft() }, now).unwrap();
        assert_eq!((recurring.repeat.times, recurring.repeat.completed, recurring.enabled), (None, 0, true));
    }

    #[test]
    fn resuming_an_enabled_job_keeps_its_next_run_and_capitals_parse() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let now = instant("2026-12-01T10:00:00Z").unwrap();
        let job = store.create(Draft { prompt: "reminder".into(), schedule: "every 1h".into(), ..Default::default() }, now).unwrap();
        store.resume(&job.id, now + Duration::minutes(30)).unwrap();
        assert_eq!(store.jobs().unwrap()[0].next_run_at.as_deref(), Some("2026-12-01T11:00:00Z"));
        assert_eq!(Schedule::parse("EVERY 30 MINUTES", now, "UTC").unwrap(), Schedule::parse("every 30 minutes", now, "UTC").unwrap());
        let fast = store.create(Draft { prompt: "tick".into(), schedule: "* * * * * */5".into(), ..Default::default() }, now).unwrap();
        assert_eq!(store.next_due_after(now).unwrap(), Some(instant(fast.next_run_at.as_deref().unwrap()).unwrap()), "the scheduler wakes for it");
    }

    #[test]
    fn a_pending_gateway_output_survives_history_byte_eviction() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_gateway(dir.path()).unwrap();
        let now = Utc::now();
        let job = store.create(Draft { prompt: "report".into(), deliver: channel(), ..Default::default() }, now).unwrap();
        let claim = store.claim_gateway_now(&job.id, "current", now).unwrap();
        store.begin(&claim, now).unwrap();
        store.transaction(|doc| {
            for i in 0..128 {
                let mut run = claim.run.clone();
                run.id = format!("past-{i}");
                run.status = RunStatus::Completed;
                run.gateway_request_id = None;
                run.output = "x".repeat(260_550);
                doc.runs.push(run);
            }
            Ok(())
        }).unwrap();
        store.finish_gateway_output(&claim, "y".repeat(262_144), now).unwrap();
        let runs = store.runs(&job.id).unwrap();
        let finished = runs.iter().find(|run| run.id == claim.run.id).unwrap();
        assert_eq!(finished.status, RunStatus::Completed);
        assert_eq!(finished.output.len(), 262_144);
        assert!(finished.has_pending_delivery());
        assert!(runs.len() < 129, "the oldest runs made room");
    }

    #[test]
    fn gateway_output_uses_the_frozen_route_and_is_adopted_for_publication() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let store = Store::open_gateway(dir.path()).unwrap();
        let job = store.create(Draft { prompt: "report".into(), deliver: channel(), paused: true, ..Default::default() }, now).unwrap();
        let claim = store.claim_gateway_now(&job.id, "once", now).unwrap();
        store.begin(&claim, now).unwrap();
        let mut changed = job.draft();
        changed.deliver = "local".into();
        store.update(&job.id, changed, now).unwrap();
        store.finish_gateway_output(&claim, "saved output".into(), now).unwrap();

        let saved = store.runs(&job.id).unwrap().remove(0);
        assert_eq!(saved.status, RunStatus::Completed);
        assert_eq!(saved.output, "saved output");
        let expected_route = channel();
        assert_eq!(saved.delivery.as_ref().map(|delivery| delivery.route.as_str()), Some(&expected_route[8..]));
        assert!(saved.has_pending_delivery());
        assert!(store.claim_gateway_now(&job.id, "another", now).is_err(), "pending publication keeps the job exclusive");
        drop(store);

        let restarted = Store::open_gateway(dir.path()).unwrap();
        let recovered = restarted.gateway_claims().unwrap();
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].run.id, claim.run.id);
        assert!(recovered[0].run.has_pending_delivery());
        restarted.record_gateway_delivery(&claim.run.id, DeliveryStatus::Queued, Some("intent-1".into())).unwrap();
        restarted.record_gateway_delivery(&claim.run.id, DeliveryStatus::Queued, Some("intent-1".into())).unwrap();
        assert!(restarted.record_gateway_delivery(&claim.run.id, DeliveryStatus::Held, Some("intent-1".into())).is_err());
        assert!(restarted.gateway_claims().unwrap().is_empty());
        assert!(restarted.claim_gateway_now(&job.id, "another", now).is_ok());
    }

    #[test]
    fn gateway_extra_prompt_is_baked_into_the_frozen_run_prompt_only() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let store = Store::open_gateway(dir.path()).unwrap();
        let job = store.create(Draft { prompt: "report".into(), paused: true, ..Default::default() }, now).unwrap();
        let claim = store.claim_gateway_now_with_extra(&job.id, "extra-1", now, Some("EXTRA_ONE")).unwrap();
        assert_eq!(claim.job.prompt, "report\n\nEXTRA_ONE");
        assert_eq!(claim.run.gateway_extra_prompt.as_deref(), Some("EXTRA_ONE"));
        assert_eq!(store.jobs().unwrap()[0].prompt, "report", "the job definition is untouched");
        drop(store);

        // The frozen prompt and the recorded extra survive a reopen, and
        // a retry under the same identity returns the original claim even
        // when it presents a different extra.
        let restarted = Store::open_gateway(dir.path()).unwrap();
        let adopted = restarted.gateway_claims().unwrap();
        assert_eq!(adopted.len(), 1);
        assert_eq!(adopted[0].job.prompt, "report\n\nEXTRA_ONE");
        assert_eq!(adopted[0].run.gateway_extra_prompt.as_deref(), Some("EXTRA_ONE"));
        let again = restarted.claim_gateway_now_with_extra(&job.id, "extra-1", now, Some("EXTRA_TWO")).unwrap();
        assert_eq!(again.run.id, claim.run.id);
        assert_eq!(again.job.prompt, "report\n\nEXTRA_ONE");

        // No extra (or an empty one) leaves the prompt unchanged and
        // records nothing.
        let plain_job = restarted.create(Draft { prompt: "plain".into(), paused: true, ..Default::default() }, now).unwrap();
        let plain = restarted.claim_gateway_now_with_extra(&plain_job.id, "plain-1", now, Some("")).unwrap();
        assert_eq!(plain.job.prompt, "plain");
        assert!(plain.run.gateway_extra_prompt.is_none());
    }

    #[test]
    fn delivery_receipt_validates_terminal_shape_and_old_runs_stay_final() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let store = Store::open_gateway(dir.path()).unwrap();
        let job = store.create(Draft { prompt: "report".into(), deliver: channel(), paused: true, ..Default::default() }, now).unwrap();
        let claim = store.claim_gateway_now(&job.id, "once", now).unwrap();
        store.begin(&claim, now).unwrap();
        store.finish_gateway_output(&claim, "saved output".into(), now).unwrap();
        assert!(store.record_gateway_delivery(&claim.run.id, DeliveryStatus::Queued, None).is_err());
        assert!(store.record_gateway_delivery(&claim.run.id, DeliveryStatus::MissingRoute, Some("intent-1".into())).is_err());
        store.record_gateway_delivery(&claim.run.id, DeliveryStatus::MissingRoute, None).unwrap();
        let saved = store.runs(&job.id).unwrap().remove(0);
        assert_eq!(saved.delivery.as_ref().map(|delivery| &delivery.status), Some(&DeliveryStatus::MissingRoute));

        let mut legacy = serde_json::to_value(&saved).unwrap();
        legacy.as_object_mut().unwrap().remove("delivery");
        let legacy: Run = serde_json::from_value(legacy).unwrap();
        assert!(legacy.delivery.is_none());
        assert!(!legacy.has_pending_delivery());
    }
    #[test]
    fn routines_move_from_their_file_once_with_their_runs() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let job = store.create(Draft { name: "Fixture".into(), prompt: "hello".into(), schedule: "every 1h".into(), ..Default::default() }, Utc::now()).unwrap();
        store.claim_now(&job.id, Utc::now()).unwrap();
        drop(store);
        // As an earlier version left it, with a field this one does not know.
        let mut saved: serde_json::Value = serde_json::from_slice(&export(dir.path()).unwrap().unwrap()).unwrap();
        saved["future"] = serde_json::json!({"kept": true});
        db::open(dir.path()).unwrap().execute("DELETE FROM documents", []).unwrap();
        let file = dir.path().join("cron").join(LEGACY);
        let bytes = serde_json::to_vec_pretty(&saved).unwrap();
        fs::write(&file, &bytes).unwrap();

        // Looking does not move it.
        assert_eq!(Store::open_view(dir.path()).unwrap().jobs().unwrap()[0].id, job.id);
        assert!(file.is_file());
        let store = Store::open(dir.path()).unwrap();
        store.pause(&job.id, Utc::now()).unwrap();
        assert!(!file.exists());
        assert_eq!(fs::read(dir.path().join("cron/jobs.json.before-sqlite")).unwrap(), bytes);
        assert_eq!(store.runs(&job.id).unwrap().len(), 1);
        let now: serde_json::Value = serde_json::from_slice(&export(dir.path()).unwrap().unwrap()).unwrap();
        assert_eq!(now["future"], saved["future"]);
        // A damaged file is reported and kept.
        let other = tempfile::tempdir().unwrap();
        fs::create_dir(other.path().join("cron")).unwrap();
        fs::write(other.path().join("cron").join(LEGACY), b"{").unwrap();
        assert!(Store::open(other.path()).is_err());
        assert_eq!(fs::read(other.path().join("cron").join(LEGACY)).unwrap(), b"{");
    }

    #[test]
    fn gateway_adopts_claim_with_frozen_definition_and_bound_session() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let store = Store::open_gateway(dir.path()).unwrap();
        let job = store.create(Draft { name: "original".into(), prompt: "first".into(), ..Draft::default() }, now).unwrap();
        let claim = store.claim_now(&job.id, now).unwrap();
        store.bind_gateway_session(&claim.run.id, "chat-1").unwrap();
        store.begin(&claim, now).unwrap();
        store.update(&job.id, Draft { name: "edited".into(), prompt: "second".into(), ..Draft::default() }, now).unwrap();
        let view = Store::open_view(dir.path()).unwrap();
        assert!(!view.owns_scheduler());
        assert_eq!(view.runs(&job.id).unwrap()[0].status, RunStatus::Running);
        drop(view);
        drop(store);
        let restarted = Store::open_gateway(dir.path()).unwrap();
        let claims = restarted.gateway_claims().unwrap();
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0].run.id, claim.run.id);
        assert_eq!(claims[0].run.gateway_session.as_deref(), Some("chat-1"));
        assert_eq!(claims[0].job.prompt, "first");
        assert_eq!(claims[0].run.status, RunStatus::Running);
        assert!(restarted.bind_gateway_session(&claim.run.id, "other").is_err());
        restarted.finish(&claims[0], Outcome::Completed { output: "done".into() }, now).unwrap();
        assert!(restarted.gateway_claims().unwrap().is_empty());
    }

    fn one_shot(store: &Store, at: DateTime<Utc>, now: DateTime<Utc>) -> Job {
        store.create(Draft { prompt: "remind me".into(), schedule: stamp(at), ..Default::default() }, now).unwrap()
    }
    fn job(store: &Store, id: &str) -> Job { store.jobs().unwrap().into_iter().find(|job| job.id == id).unwrap() }

    #[test]
    fn one_shot_edits_keep_pauses_and_new_times() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let now = Utc::now();
        let at = now + Duration::minutes(5);
        let later = at + Duration::days(1);

        // 41: moved to a new time while its old occurrence runs.
        let moved = one_shot(&store, at, now);
        let claim = store.claim_due(at).unwrap().remove(0);
        store.begin(&claim, at).unwrap();
        let mut draft = job(&store, &moved.id).draft();
        draft.schedule = stamp(later);
        store.update(&moved.id, draft, at).unwrap();
        store.finish(&claim, Outcome::Completed { output: "done".into() }, at).unwrap();
        let after = job(&store, &moved.id);
        assert_eq!((after.enabled, after.next_run_at.clone()), (true, Some(stamp(later))), "the new occurrence survives");

        // 43: paused while it ran, then given a new time.
        let paused = one_shot(&store, at, now);
        let claim = store.claim_due(at).unwrap().into_iter().find(|c| c.job.id == paused.id).unwrap();
        store.begin(&claim, at).unwrap();
        store.pause(&paused.id, at).unwrap();
        store.finish(&claim, Outcome::Completed { output: "done".into() }, at).unwrap();
        let mut draft = job(&store, &paused.id).draft();
        draft.schedule = stamp(later);
        let edited = store.update(&paused.id, draft, at).unwrap();
        assert!(!edited.enabled && edited.next_run_at.is_none(), "the pause holds");

        // 44: an extra manual run of a finished one-shot, then a new time.
        let finished = one_shot(&store, at, now);
        let claim = store.claim_due(at).unwrap().into_iter().find(|c| c.job.id == finished.id).unwrap();
        store.begin(&claim, at).unwrap();
        store.finish(&claim, Outcome::Completed { output: "done".into() }, at).unwrap();
        let extra = store.claim_now(&finished.id, at).unwrap();
        store.begin(&extra, at).unwrap();
        store.finish(&extra, Outcome::Completed { output: "again".into() }, at).unwrap();
        assert_eq!(job(&store, &finished.id).state, "completed", "a manual run does not pause it");
        let mut draft = job(&store, &finished.id).draft();
        draft.schedule = stamp(later);
        assert!(store.update(&finished.id, draft, at).unwrap().enabled, "it can be rescheduled");

        // 57: a finished one-shot whose timezone alone changes, well after it ran.
        let done = one_shot(&store, at, now);
        let claim = store.claim_due(at).unwrap().into_iter().find(|c| c.job.id == done.id).unwrap();
        store.begin(&claim, at).unwrap();
        store.finish(&claim, Outcome::Completed { output: "done".into() }, at).unwrap();
        let mut draft = job(&store, &done.id).draft();
        draft.timezone = "America/New_York".into();
        let kept = store.update(&done.id, draft, later).unwrap();
        assert_eq!(kept.state, "completed");
    }

    #[test]
    fn a_skipped_one_shot_stays_finished_when_renamed() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let now = Utc::now();
        let at = now + Duration::minutes(5);
        let missed = one_shot(&store, at, now);
        assert!(store.claim_due(at + Duration::hours(3)).unwrap().is_empty(), "outside the catch-up window");
        let mut draft = job(&store, &missed.id).draft();
        draft.name = "Renamed".into();
        let renamed = store.update(&missed.id, draft, at + Duration::hours(3)).unwrap();
        assert_eq!((renamed.enabled, renamed.state.as_str(), renamed.next_run_at), (false, "completed", None));
    }

    #[test]
    fn the_longest_waiting_due_job_is_claimed_first() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let now = Utc::now();
        let jobs: Vec<_> = (0..3).map(|n| store.create(Draft { prompt: format!("job {n}"), schedule: "every 1m".into(), catch_up: Some(true), ..Default::default() }, now).unwrap()).collect();
        // The third job has waited longest.
        for (job, minutes) in jobs.iter().zip([1, 1, 30]) {
            store.transaction(|document| {
                find(document, &job.id)?.next_run_at = Some(stamp(now - Duration::minutes(minutes)));
                Ok(())
            }).unwrap();
        }
        let claimed: Vec<_> = store.claim_due(now).unwrap().into_iter().map(|claim| claim.job.id).collect();
        assert!(claimed.contains(&jobs[2].id), "{claimed:?}");
    }

    #[test]
    fn a_finished_one_shot_given_a_new_time_runs_again() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let now = Utc::now();
        let at = now + Duration::minutes(5);
        let job = store.create(Draft { prompt: "remind me".into(), schedule: stamp(at), ..Default::default() }, now).unwrap();
        let claims = store.claim_due(at).unwrap();
        store.begin(&claims[0], at).unwrap();
        store.finish(&claims[0], Outcome::Completed { output: "done".into() }, at).unwrap();
        let done = store.jobs().unwrap().remove(0);
        assert_eq!((done.enabled, done.state.as_str()), (false, "completed"));

        // Renaming it leaves it finished.
        let mut renamed = done.draft();
        renamed.name = "Reminder".into();
        let kept = store.update(&job.id, renamed, at).unwrap();
        assert_eq!((kept.enabled, kept.next_run_at.as_deref()), (false, None));

        let later = at + Duration::days(1);
        let mut moved = kept.draft();
        moved.schedule = stamp(later);
        let rescheduled = store.update(&job.id, moved, at).unwrap();
        assert_eq!((rescheduled.enabled, rescheduled.state.as_str()), (true, "scheduled"));
        assert_eq!(rescheduled.next_run_at, Some(stamp(later)));
        assert_eq!(store.claim_due(later).unwrap().len(), 1);

        // A paused job stays paused through an edit.
        let paused = store.create(Draft { prompt: "later".into(), schedule: "every 1h".into(), ..Default::default() }, now).unwrap();
        store.pause(&paused.id, now).unwrap();
        let paused = store.jobs().unwrap().into_iter().find(|j| j.id == paused.id).unwrap();
        let mut edited = paused.draft();
        edited.schedule = "every 2h".into();
        let edited = store.update(&paused.id, edited, now).unwrap();
        assert_eq!((edited.enabled, edited.next_run_at.as_deref()), (false, None));
    }

    #[test]
    fn reading_an_item_at_capacity_preserves_both_results() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let now = Utc::now();
        let job = store.create(Draft { name: "Fixture".into(), prompt: "Summarize".into(), paused: true, ..Default::default() }, now).unwrap();
        store.transaction(|doc| {
            upsert_inbox_item(&mut doc.inbox, "old-result", &job, None, None, "Earlier output", now);
            upsert_inbox_item(&mut doc.inbox, "new-run", &job, None, None, "Latest output", now);
            doc.inbox.last_mut().unwrap().id = "new-result".into();
            doc.extra.insert("fixture_padding".into(), serde_json::json!(""));
            let remaining = MAX_BYTES as usize - saved_size(&doc.to_saved()?);
            doc.extra.insert("fixture_padding".into(), serde_json::json!("x".repeat(remaining)));
            Ok(())
        }).unwrap();

        let marked = store.set_inbox_read("new-result", true, now).unwrap()
            .expect("the item ID identifies the result independently of its run ID");
        assert!(!marked.unread && marked.read_at.is_some());
        drop(store);
        let store = Store::open(dir.path()).unwrap();
        let page = store.inbox_page(2, 0).unwrap();
        assert_eq!((page.total_count, page.unread_count), (2, 1));
        assert!(page.items.iter().any(|item| item.id == "old-result" && item.unread && item.output == "Earlier output"));
        assert!(page.items.iter().any(|item| item.id == "new-result" && !item.unread && item.output == "Latest output"));
        assert_eq!(store.inbox_page(1, 1).unwrap().next_offset, None);
        let unmarked = store.set_inbox_read("new-run", false, now).unwrap().unwrap();
        assert_eq!(unmarked.id, "new-result");
        assert!(unmarked.unread && unmarked.read_at.is_none());
    }

    #[test]
    fn inbox_keeps_items_at_its_exact_budget_and_separates_read_receipts() {
        let now = Utc::now();
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let job = store.create(Draft { prompt: "Summarize".into(), paused: true, ..Default::default() }, now).unwrap();
        let mut inbox = Vec::new();
        upsert_inbox_item(&mut inbox, "first", &job, None, None, "Earlier", now);
        upsert_inbox_item(&mut inbox, "second", &job, None, None, "Latest", now);
        let budget = inbox.iter().map(inbox_item_bytes).sum();
        assert_eq!(inbox_read_state_bytes(&inbox[0]), 0);
        let unread = serde_json::to_string(&inbox[0]).unwrap().len();
        inbox[0].unread = false;
        inbox[0].read_at = Some(stamp(now));
        let read = serde_json::to_string(&inbox[0]).unwrap().len();
        assert_eq!(inbox_read_state_bytes(&inbox[0]), read - unread);
        retain_inbox_within_budget(&mut inbox, 2, budget);
        assert_eq!(inbox.len(), 2);
        upsert_inbox_item(&mut inbox, "third", &job, None, None, "Newest", now);
        retain_inbox_within_budget(&mut inbox, 1, usize::MAX);
        assert_eq!(inbox.len(), 1);
        retain_inbox_within_budget(&mut inbox, 1, 0);
        assert_eq!(inbox.len(), 1, "the newest item survives an exhausted byte budget");
        assert_eq!(inbox[0].id, "third");
    }

    #[test]
    fn scheduled_channel_delivery_requires_a_complete_route_id() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let now = Utc::now();
        for invalid in ["a".repeat(63), "z".repeat(64)] {
            let draft = Draft {
                prompt: "Summarize".into(), paused: true, deliver: format!("channel:route-{invalid}"),
                ..Default::default()
            };
            assert!(store.create(draft, now).is_err());
        }
    }

    #[test]
    fn shared_inbox_quota_evicts_prior_results_before_shortening_a_new_result() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let now = Utc::now();
        let job = store.create(Draft { prompt: "Summarize".into(), paused: true, ..Default::default() }, now).unwrap();
        assert!(!job.delivers_to_inbox());
        store.transaction(|doc| {
            upsert_inbox_item(&mut doc.inbox, "older", &job, None, None, &"first".repeat(3000), now);
            upsert_inbox_item(&mut doc.inbox, "retained", &job, None, None, "Retained result", now + Duration::seconds(1));
            doc.extra.insert("fixture_padding".into(), serde_json::json!(""));
            let remaining = MAX_BYTES as usize - saved_size(&doc.to_saved()?);
            doc.extra.insert("fixture_padding".into(), serde_json::json!("x".repeat(remaining)));
            Ok(())
        }).unwrap();
        store.transaction(|doc| {
            upsert_inbox_item(&mut doc.inbox, "latest", &job, None, None, "Complete result", now + Duration::seconds(2));
            Ok(())
        }).unwrap();
        let items = store.inbox_items(10).unwrap().0;
        assert_eq!(items.len(), 2, "eviction stops after freeing enough space");
        assert_eq!(items[0].id, "latest");
        assert_eq!(items[0].output, "Complete result");
        assert_eq!(items[1].id, "retained");
        assert_eq!(items[1].output, "Retained result");
    }

    #[test]
    fn shared_inbox_quota_keeps_a_shortened_result_when_history_cannot_make_room() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let now = Utc::now();
        let job = store.create(Draft { prompt: "Summarize".into(), paused: true, ..Default::default() }, now).unwrap();
        let cutoff_result = format!("{}{}", "x".repeat(4064), "\"".repeat(32));
        let full = store.transaction(|doc| {
            upsert_inbox_item(&mut doc.inbox, "at-cutoff", &job, None, None, &cutoff_result, now);
            doc.extra.insert("fixture_padding".into(), serde_json::json!(""));
            let remaining = MAX_BYTES as usize + 1 - saved_size(&doc.to_saved()?);
            doc.extra.insert("fixture_padding".into(), serde_json::json!("x".repeat(remaining)));
            Ok(())
        });
        assert!(full.is_err(), "an output at the compaction cutoff remains intact");
        assert!(store.inbox_items(10).unwrap().0.is_empty());
        store.transaction(|doc| {
            doc.extra.insert("fixture_padding".into(), serde_json::json!(""));
            let remaining = MAX_BYTES as usize - 6144 - saved_size(&doc.to_saved()?);
            doc.extra.insert("fixture_padding".into(), serde_json::json!("x".repeat(remaining)));
            Ok(())
        }).unwrap();
        store.transaction(|doc| {
            upsert_inbox_item(&mut doc.inbox, "large-result", &job, None, None, &"内容".repeat(2000), now);
            Ok(())
        }).unwrap();
        let item = store.inbox_items(10).unwrap().0.pop().unwrap();
        assert_eq!(item.id, "large-result");
        assert!(item.output.starts_with("内容"));
        assert!(item.output.ends_with("… (output shortened)"));
        assert!((4092..=4096).contains(&item.output.len()));
    }

    #[test]
    fn tight_store_compacts_a_completing_channel_run_and_keeps_its_receipt() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let store = Store::open_gateway(dir.path()).unwrap();
        let job = store.create(Draft { prompt: "report".into(), deliver: channel(), ..Default::default() }, now).unwrap();
        let claim = store.claim_gateway_now(&job.id, "script-report", now).unwrap();
        store.begin(&claim, now).unwrap();
        store.transaction(|doc| {
            doc.extra.insert("fixture_padding".into(), serde_json::json!(""));
            let remaining = MAX_BYTES as usize - RUN_COMPLETION_RESERVE - saved_size(&doc.to_saved()?);
            doc.extra.insert("fixture_padding".into(), serde_json::json!("x".repeat(remaining)));
            Ok(())
        }).unwrap();

        store.finish_gateway_output(&claim, "result".repeat(20_000), now).unwrap();
        let run = store.runs(&job.id).unwrap().pop().unwrap();
        assert_eq!(run.status, RunStatus::Completed);
        assert!(run.has_pending_delivery());
        assert!(run.output.starts_with("result") && run.output.ends_with("… (output shortened)"));
    }

    #[test]
    fn pending_inbox_receipts_keep_space_for_their_output() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let store = Store::open_gateway(dir.path()).unwrap();
        let job = store.create(Draft { prompt: "report".into(), deliver: "inbox".into(), ..Default::default() }, now).unwrap();
        let claim = store.claim_gateway_now(&job.id, "script-report", now).unwrap();
        store.begin(&claim, now).unwrap();
        let output = "a".repeat(8192);
        let fill = |headroom| store.transaction(|doc| {
            doc.extra.insert("fixture_padding".into(), serde_json::json!(""));
            let remaining = MAX_BYTES as usize - headroom - saved_size(&doc.to_saved()?);
            doc.extra.insert("fixture_padding".into(), serde_json::json!("x".repeat(remaining)));
            Ok(())
        });
        assert!(fill(96 * 1024).is_err());
        fill(128 * 1024).unwrap();
        store.finish_gateway_output(&claim, output.clone(), now).unwrap();
        assert!(fill(1024).is_err());
        fill(64 * 1024).unwrap();
        store.publish_inbox_delivery(&claim.run.id, now).unwrap();
        assert_eq!(store.inbox_items(10).unwrap().0[0].output, output);
    }

    #[test]
    fn inbox_delivery_publishes_once_recovers_after_restart_and_tracks_read_state() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let store = Store::open_gateway(dir.path()).unwrap();
        let job = store.create(Draft { name: "Morning brief".into(), prompt: "summarize".into(), deliver: "inbox".into(), paused: true, ..Default::default() }, now).unwrap();
        assert!(job.delivers_to_inbox());

        // Interrupt after committing run output and before Inbox publication.
        let claim = store.claim_gateway_now(&job.id, "pending-inbox", now).unwrap();
        store.bind_gateway_session(&claim.run.id, "run-chat-1").unwrap();
        store.bind_gateway_routine(&claim.run.id, "routine-chat-1").unwrap();
        store.begin(&claim, now).unwrap();
        store.finish_gateway_output(&claim, "a".repeat(320), now).unwrap();
        assert!(store.inbox_items(10).unwrap().0.is_empty());
        drop(store);

        // Restart recovers the pending Inbox publication idempotently.
        let restarted = Store::open_gateway(dir.path()).unwrap();
        let claims = restarted.gateway_claims().unwrap();
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0].run.delivery.as_ref().map(|d| (d.route.as_str(), d.status)), Some(("inbox", DeliveryStatus::Pending)));
        let item = restarted.publish_inbox_delivery(&claim.run.id, now + Duration::seconds(1)).unwrap();
        assert_eq!(item.run_id, claim.run.id);
        assert_eq!(item.job_id, job.id);
        assert_eq!(item.job_name, "Morning brief");
        assert_eq!(item.session_id.as_deref(), Some("run-chat-1"));
        assert_eq!(item.routine_session_id.as_deref(), Some("routine-chat-1"));
        assert_eq!(item.preview.len(), INBOX_PREVIEW_CHARS);
        assert_eq!(item.output.len(), 320);
        assert!(item.unread);
        assert!(restarted.gateway_claims().unwrap().is_empty());

        // Read/unread transitions work by item ID or linked session ID; unknown ID returns None.
        let read = restarted.set_inbox_read(&item.id, true, now + Duration::seconds(2)).unwrap().unwrap();
        assert!(!read.unread && read.read_at.is_some());
        assert_eq!(restarted.inbox_items(10).unwrap().1, 0);
        // Retrying publication after read never duplicates the item or resets read state.
        let retried = restarted.publish_inbox_delivery(&claim.run.id, now + Duration::seconds(3)).unwrap();
        assert_eq!(retried.id, item.id);
        assert!(!retried.unread);
        assert_eq!(restarted.inbox_items(10).unwrap().0.len(), 1);

        let unread = restarted.set_inbox_read("run-chat-1", false, now + Duration::seconds(4)).unwrap().unwrap();
        assert!(unread.unread && unread.read_at.is_none());
        assert_eq!(restarted.inbox_items(10).unwrap().1, 1);
        assert!(restarted.set_inbox_read("unknown-id", true, now).unwrap().is_none());

        // Atomic agent finish_gateway_inbox links chats and marks Delivered.
        let claim2 = restarted.claim_gateway_now(&job.id, "agent-inbox", now + Duration::seconds(5)).unwrap();
        restarted.bind_gateway_session(&claim2.run.id, "run-chat-2").unwrap();
        restarted.bind_gateway_routine(&claim2.run.id, "routine-chat-1").unwrap();
        restarted.begin(&claim2, now + Duration::seconds(5)).unwrap();
        let item2 = restarted.finish_gateway_inbox(&claim2, "second brief".into(), now + Duration::seconds(6)).unwrap();
        let (page, unread_total) = restarted.inbox_items(1).unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].id, item2.id, "newest item first");
        assert_eq!(unread_total, 2, "unread_count covers the full inbox");
        assert!(restarted.set_inbox_read("routine-chat-1", true, now).unwrap().is_none());
        assert_eq!(restarted.inbox_items(10).unwrap().1, 2, "the shared routine ID cannot acknowledge either run");
        let read = restarted.set_inbox_read("run-chat-2", true, now).unwrap().unwrap();
        assert_eq!(read.id, item2.id);
        assert!(!read.unread);
        assert!(validate_gateway_delivery(DeliveryStatus::Delivered, None).is_err());
        assert!(validate_gateway_delivery(DeliveryStatus::Delivered, Some("id")).is_ok());
    }

    #[test]
    fn inbox_byte_retention_and_offset_pagination_keep_store_healthy_and_items_reachable() {
        let dir = tempfile::tempdir().unwrap();
        let now = Utc::now();
        let store = Store::open_gateway(dir.path()).unwrap();
        let job = store.create(Draft { name: "Bulk Digest".into(), prompt: "digest".into(), deliver: "inbox".into(), paused: true, ..Default::default() }, now).unwrap();

        // Insert 205 retained items (> INBOX_LIST_MAX=200) and verify every item is reachable via offset.
        store.transaction(|doc| {
            for i in 0..205usize {
                upsert_inbox_item(
                    &mut doc.inbox,
                    &format!("run-{i:03}"),
                    &job,
                    None,
                    None,
                    &format!("item {i}"),
                    now + Duration::seconds(i as i64),
                );
            }
            Ok(())
        }).unwrap();
        let first = store.inbox_page(INBOX_LIST_MAX, 0).unwrap();
        assert_eq!((first.items.len(), first.total_count, first.unread_count, first.offset, first.next_offset), (200, 205, 205, 0, Some(200)));
        assert_eq!(first.items[0].id, "run-204");
        let second = store.inbox_page(INBOX_LIST_MAX, 200).unwrap();
        assert_eq!((second.items.len(), second.total_count, second.offset, second.next_offset), (5, 205, 200, None));
        assert_eq!(second.items.last().unwrap().id, "run-000", "oldest retained item is reachable");

        // Large 256 KiB results evict older Inbox items within MAX_INBOX_BYTES so deliveries never block.
        let large = "x".repeat(256 * 1024);
        store.transaction(|doc| {
            doc.inbox.clear();
            for i in 0..40usize {
                upsert_inbox_item(
                    &mut doc.inbox,
                    &format!("big-{i:03}"),
                    &job,
                    None,
                    None,
                    &large,
                    now + Duration::seconds(1000 + i as i64),
                );
            }
            Ok(())
        }).unwrap();
        let big_page = store.inbox_page(INBOX_LIST_MAX, 0).unwrap();
        assert_eq!(big_page.total_count, 31, "the 8 MiB Inbox keeps 31 full 256 KiB results");
        assert_eq!(big_page.items[0].id, "big-039", "newest large delivery is retained");
        let total_bytes: usize = big_page.items.iter().map(inbox_item_bytes).sum();
        assert!(total_bytes <= MAX_INBOX_BYTES, "inbox stays within byte budget: {total_bytes}");
    }
}
