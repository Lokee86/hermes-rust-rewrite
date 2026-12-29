//! Scoped machine permissions for optional integrations: browser, screen and vault fill.
//!
//! A person decides, per named machine, profile, session and action, whether the agent may act:
//! allow once, allow for this session, deny, take over, revoke or reconnect. The journal lives in
//! `<profile>/machine-access.json` under a lock file, so the desktop, the gateway and a plugin
//! child agree without shared memory. The profile is the file itself: another profile can never
//! read or satisfy these decisions.
//!
//! Every machine carries its own `epoch`. A restricting decision on that machine (a denial, a
//! revocation, a reconnect, a takeover or a hand back) raises it, so work admitted under an
//! earlier decision can tell that control changed underneath it: [`observe`] runs a write only
//! while its lease is still current, and a takeover followed by a hand back does not revive an
//! admission made before it. A permission file that exists but cannot be read fails closed:
//! nothing is admitted, so an unreadable journal never grants access.
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io::Write,
    path::{Path, PathBuf},
};

const JOURNAL: &str = "machine-access.json";
const LOCK: &str = "machine-access.lock";

/// What the agent wants to do on a machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Action {
    /// Read what a target shows (a page, a file list).
    Read,
    /// Watch a target without acting on it (a screenshot, a thumbnail).
    Watch,
    /// Drive a target (click, type, navigate a form, download).
    Drive,
    /// A person taking control of the target; the agent never admits this itself.
    Takeover,
    /// Use a saved credential through the vault broker.
    VaultUse,
}

impl Action {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Watch => "watch",
            Self::Drive => "drive",
            Self::Takeover => "takeover",
            Self::VaultUse => "vault-use",
        }
    }
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "read" => Some(Self::Read),
            "watch" => Some(Self::Watch),
            "drive" => Some(Self::Drive),
            "takeover" => Some(Self::Takeover),
            "vault-use" => Some(Self::VaultUse),
            _ => None,
        }
    }
}

/// The machine, conversation and action one decision is bound to. The profile is the journal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scope {
    pub machine: String,
    pub session: String,
    pub action: Action,
}

impl Scope {
    pub fn new(machine: impl Into<String>, session: impl Into<String>, action: Action) -> Self {
        Self { machine: machine.into(), session: session.into(), action }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Grant {
    machine: String,
    session: String,
    action: Action,
}

impl Grant {
    fn of(scope: &Scope) -> Self {
        Self { machine: scope.machine.clone(), session: scope.session.clone(), action: scope.action }
    }
    fn matches(&self, scope: &Scope) -> bool {
        self.machine == scope.machine && self.session == scope.session && self.action == scope.action
    }
}

/// A person in control of one machine. Only they (at this epoch) can hand it back.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hold {
    pub viewer: String,
    pub epoch: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Active {
    id: u64,
    machine: String,
    session: String,
    action: Action,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct State {
    #[serde(default)]
    epochs: BTreeMap<String, u64>,
    #[serde(default)]
    grants: Vec<Grant>,
    #[serde(default)]
    permits: Vec<Grant>,
    #[serde(default)]
    holds: BTreeMap<String, Hold>,
    #[serde(default)]
    leases: Vec<Active>,
    #[serde(default)]
    next_id: u64,
}

impl State {
    fn epoch(&self, machine: &str) -> u64 {
        self.epochs.get(machine).copied().unwrap_or(0)
    }
}

/// Permission to act on one scope while its machine stays at `epoch`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lease {
    id: u64,
    scope: Scope,
    epoch: u64,
}

impl Lease {
    pub fn scope(&self) -> &Scope {
        &self.scope
    }
    pub fn epoch(&self) -> u64 {
        self.epoch
    }
}

fn path(profile: &Path) -> PathBuf {
    profile.join(JOURNAL)
}

fn lock(profile: &Path) -> Result<std::fs::File> {
    let file = std::fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(profile.join(LOCK))?;
    fs2::FileExt::lock_exclusive(&file)?;
    Ok(file)
}

/// Fails closed: an unreadable journal is an error, never an empty one.
fn read(path: &Path) -> Result<State> {
    match std::fs::read(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
        Err(error) => Err(error).context("The machine permission file could not be read"),
        Ok(bytes) => serde_json::from_slice(&bytes).context("The machine permission file is corrupt"),
    }
}

fn retry_replace(kind: std::io::ErrorKind, windows: bool) -> bool {
    windows && kind == std::io::ErrorKind::PermissionDenied
}

fn write(path: &Path, state: &State) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(path.parent().context("journal has a folder")?)?;
    file.write_all(&serde_json::to_vec(state)?)?;
    // Windows refuses a replace for a moment while another reader or a scanner holds the file.
    for _ in 0..40 {
        match file.persist(path) {
            Ok(_) => return Ok(()),
            Err(error) => {
                if !retry_replace(error.error.kind(), cfg!(windows)) {
                    return Err(error.error.into());
                }
                file = error.file;
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
        }
    }
    bail!("The machine permission file stayed locked")
}

/// Runs `change` under the cross-process lock. `true` writes the journal; `false` leaves the file
/// untouched. Epochs move only in [`takeover`] and [`hand_back`], where control of the machine
/// changes; every other restricting decision removes the admissions it covers.
fn change(profile: &Path, change: impl FnOnce(&mut State) -> Result<bool>) -> Result<()> {
    let path = path(profile);
    profile_ready(profile)?;
    let _lock = lock(profile)?;
    let mut state = read(&path)?;
    if change(&mut state)? {
        write(&path, &state)?;
    }
    Ok(())
}

fn profile_ready(profile: &Path) -> Result<()> {
    std::fs::create_dir_all(profile)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(profile, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn scope_text(scope: &Scope) -> String {
    format!("{} on {} for this session", scope.action.as_str(), scope.machine)
}

/// Allow exactly one admission of `scope`. The next admission consumes the permit. A permit
/// grants nothing that was refused before, so it raises no epoch.
pub fn allow_once(profile: &Path, scope: &Scope) -> Result<()> {
    ensure!(!scope.machine.is_empty(), "A machine name is required");
    change(profile, |state| {
        state.permits.retain(|grant| !grant.matches(scope));
        state.permits.push(Grant::of(scope));
        Ok(true)
    })
}

/// Allow `scope` for the rest of this session, until revoked or the session reconnects.
pub fn allow_session(profile: &Path, scope: &Scope) -> Result<()> {
    ensure!(!scope.machine.is_empty(), "A machine name is required");
    change(profile, |state| {
        if !state.grants.iter().any(|grant| grant.matches(scope)) {
            state.grants.push(Grant::of(scope));
        }
        Ok(true)
    })
}

/// Deny `scope`: drop any standing grant and pending permit, and stale every active lease of
/// that scope on its machine.
pub fn deny(profile: &Path, scope: &Scope) -> Result<()> {
    change(profile, |state| {
        let before = (state.grants.len(), state.permits.len(), state.leases.len());
        state.grants.retain(|grant| !grant.matches(scope));
        state.permits.retain(|grant| !grant.matches(scope));
        state.leases.retain(|lease| !(lease.machine == scope.machine && lease.session == scope.session && lease.action == scope.action));
        let after = (state.grants.len(), state.permits.len(), state.leases.len());
        Ok(before != after)
    })
}

/// Revoke every decision for `machine`: nothing admitted there before this call stays valid.
pub fn revoke(profile: &Path, machine: &str) -> Result<()> {
    change(profile, |state| {
        let before = (state.grants.len(), state.permits.len(), state.leases.len(), state.holds.len());
        state.grants.retain(|grant| grant.machine != machine);
        state.permits.retain(|grant| grant.machine != machine);
        state.leases.retain(|lease| lease.machine != machine);
        state.holds.remove(machine);
        let after = (state.grants.len(), state.permits.len(), state.leases.len(), state.holds.len());
        Ok(before != after)
    })
}

/// A new connection for `session` starts with no earlier "allow for this session" kept: its
/// grants, permits and active admissions go. Other sessions keep theirs, and no epoch moves.
pub fn reconnect(profile: &Path, session: &str) -> Result<()> {
    change(profile, |state| {
        let before = (state.grants.len(), state.permits.len(), state.leases.len());
        state.grants.retain(|grant| grant.session != session);
        state.permits.retain(|grant| grant.session != session);
        state.leases.retain(|lease| lease.session != session);
        let after = (state.grants.len(), state.permits.len(), state.leases.len());
        Ok(before != after)
    })
}

/// A person takes control of `machine`: every agent admission there is refused until they hand
/// back. A second viewer is refused while another holds it; the same viewer taking over again
/// changes nothing.
pub fn takeover(profile: &Path, machine: &str, viewer: &str) -> Result<u64> {
    ensure!(!machine.is_empty(), "A machine name is required");
    ensure!(!viewer.trim().is_empty(), "A viewer id is required");
    let path = path(profile);
    profile_ready(profile)?;
    let _lock = lock(profile)?;
    let mut state = read(&path)?;
    if let Some(hold) = state.holds.get(machine) {
        if hold.viewer == viewer {
            return Ok(hold.epoch);
        }
        bail!("Another viewer holds control of {machine}");
    }
    let epoch = state.epoch(machine) + 1;
    state.holds.insert(machine.to_owned(), Hold { viewer: viewer.to_owned(), epoch });
    state.epochs.insert(machine.to_owned(), epoch);
    write(&path, &state)?;
    Ok(epoch)
}

/// The holder hands `machine` back. Another viewer, or a claim made at another epoch, is
/// refused. Raises the machine's epoch so no admission made under the takeover stays valid.
pub fn hand_back(profile: &Path, machine: &str, viewer: &str, held_epoch: u64) -> Result<u64> {
    let path = path(profile);
    let _lock = lock(profile)?;
    let mut state = read(&path)?;
    let Some(hold) = state.holds.get(machine) else { return Ok(state.epoch(machine)) };
    ensure!(hold.viewer == viewer && hold.epoch == held_epoch, "Only the viewer in control can hand back");
    state.holds.remove(machine);
    let epoch = state.epoch(machine) + 1;
    state.epochs.insert(machine.to_owned(), epoch);
    write(&path, &state)?;
    Ok(epoch)
}

/// Who holds `machine` now, if a person does.
pub fn hold(profile: &Path, machine: &str) -> Result<Option<Hold>> {
    Ok(read(&path(profile))?.holds.get(machine).cloned())
}

/// The machine's current epoch: the number a [`Lease`] binds to.
pub fn epoch(profile: &Path, machine: &str) -> Result<u64> {
    Ok(read(&path(profile))?.epoch(machine))
}

/// Whether `scope` may be acted on right now, without consuming a permit.
pub fn allowed(profile: &Path, scope: &Scope) -> Result<bool> {
    let state = read(&path(profile))?;
    if state.holds.contains_key(&scope.machine) {
        return Ok(false);
    }
    Ok(state.grants.iter().any(|grant| grant.matches(scope)) || state.permits.iter().any(|grant| grant.matches(scope)))
}

/// Admit one action under the current decision. A takeover refuses every action; a one-shot
/// permit is consumed by this call; anything else needs a standing grant for the exact scope.
pub fn admit(profile: &Path, scope: &Scope) -> Result<Lease> {
    ensure!(scope.action != Action::Takeover, "Only a person can take over a machine");
    let path = path(profile);
    profile_ready(profile)?;
    let _lock = lock(profile)?;
    let mut state = read(&path)?;
    if state.holds.contains_key(&scope.machine) {
        bail!("A person holds control of {}", scope.machine);
    }
    if let Some(index) = state.permits.iter().position(|permit| permit.matches(scope)) {
        state.permits.remove(index);
    } else if !state.grants.iter().any(|grant| grant.matches(scope)) {
        bail!("No permission for {}", scope_text(scope));
    }
    state.next_id += 1;
    let lease = Lease { id: state.next_id, scope: scope.clone(), epoch: state.epoch(&scope.machine) };
    state.leases.push(Active {
        id: lease.id,
        machine: scope.machine.clone(),
        session: scope.session.clone(),
        action: scope.action,
    });
    write(&path, &state)?;
    Ok(lease)
}

/// Run `write` only while `lease` is still current: under the journal lock, with its machine at
/// the same epoch, no takeover there and its admission still listed. A denial, revocation,
/// reconnect, takeover or hand back claimed since admission makes it stale and nothing runs.
pub fn observe(profile: &Path, lease: &Lease, write: impl FnOnce() -> Result<()>) -> Result<bool> {
    let path = path(profile);
    let _lock = lock(profile)?;
    let state = read(&path)?;
    let current = state.epoch(&lease.scope.machine) == lease.epoch
        && !state.holds.contains_key(&lease.scope.machine)
        && state.leases.iter().any(|active| active.id == lease.id);
    if !current {
        return Ok(false);
    }
    write()?;
    Ok(true)
}

/// End an admission. The lease cannot be observed again afterwards; other admissions stay valid.
pub fn release(profile: &Path, lease: &Lease) -> Result<()> {
    let path = path(profile);
    let _lock = lock(profile)?;
    let mut state = read(&path)?;
    let before = state.leases.len();
    state.leases.retain(|active| active.id != lease.id);
    if state.leases.len() != before {
        write(&path, &state)?;
    }
    Ok(())
}

/// The permissions this profile holds, for a person to read: each machine's epoch, standing
/// grants, pending one-shot permits, who holds a machine and how many admissions are live.
/// Viewer ids stay private.
pub fn view(profile: &Path) -> Result<serde_json::Value> {
    let state = read(&path(profile))?;
    let grant = |g: &Grant| {
        serde_json::json!({"machine": g.machine, "session": g.session, "action": g.action.as_str()})
    };
    let holds: Vec<serde_json::Value> = state.holds.iter().map(|(machine, hold)| {
        serde_json::json!({"machine": machine, "epoch": hold.epoch})
    }).collect();
    Ok(serde_json::json!({
        "epochs": state.epochs,
        "grants": state.grants.iter().map(grant).collect::<Vec<_>>(),
        "permits": state.permits.iter().map(grant).collect::<Vec<_>>(),
        "holds": holds,
        "leases": state.leases.len(),
    }))
}

#[cfg(test)]
mod tests;
