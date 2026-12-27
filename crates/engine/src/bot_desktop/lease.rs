//! Who may drive a bot's screen: the agent (the default) or exactly one human viewer
//! (bots/desktop/lease.py). The lease is the one truth the live view (a non-holder's input is
//! dropped), the thumbnail (no frame while a human holds it: they may be typing a password) and
//! the Screen pane (Take over / Hand back) agree on.
//!
//! It lives on disk, `<agent>/bot-desktop/lease.json` under a lock file, because the processes
//! that must agree (the app, the agent's gateway) share no memory. `epoch` rises on every change,
//! so work admitted under one lease can tell control moved underneath it. A file that exists but
//! cannot be read fails closed: the human holds it, so an unreadable lease never lets the agent act.
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::{io::Write, path::{Path, PathBuf}};

pub const AGENT: &str = "agent";
pub const HUMAN: &str = "human";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Lease {
    pub holder: String,
    #[serde(default)]
    pub viewer_id: Option<String>,
    #[serde(default)]
    pub since: f64,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub epoch: u64,
}

impl Default for Lease {
    fn default() -> Self { Self { holder: AGENT.into(), viewer_id: None, since: now(), reason: String::new(), epoch: 0 } }
}

impl Lease {
    pub fn human(&self) -> bool { self.holder == HUMAN }
    /// Whether this viewer is the one in control.
    pub fn held_by(&self, viewer: &str) -> bool { self.human() && self.viewer_id.as_deref() == Some(viewer) }
}

fn now() -> f64 { std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64()) }

fn path(home: &Path) -> PathBuf { home.join("bot-desktop").join("lease.json") }

/// The lease as anyone outside may see it: the holder's viewer id is a capability (whoever
/// presents it can release the lease), so it is replaced by a short hash its holder can match.
pub fn public_view(lease: &Lease) -> serde_json::Value {
    let mut value = serde_json::to_value(lease).unwrap_or_default();
    value["viewer_id"] = serde_json::Value::Null;
    value["viewer_hash"] = lease.viewer_id.as_deref().map(viewer_hash).into();
    value
}

pub fn viewer_hash(viewer: &str) -> String {
    ring::digest::digest(&ring::digest::SHA256, viewer.as_bytes()).as_ref()[..6].iter().map(|b| format!("{b:02x}")).collect()
}

fn read(path: &Path) -> Lease {
    let corrupt = |reason: &str| Lease { holder: HUMAN.into(), reason: reason.into(), ..Lease::default() };
    match std::fs::read(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Lease::default(),
        Err(_) => corrupt("lease file unreadable"),
        Ok(bytes) => match serde_json::from_slice::<Lease>(&bytes) {
            Ok(lease) if lease.holder == AGENT || lease.holder == HUMAN => lease,
            _ => corrupt("lease file corrupt"),
        },
    }
}

fn write(path: &Path, lease: &Lease) -> Result<()> {
    let folder = path.parent().expect("lease path has a folder");
    super::private_dir(folder)?;
    let mut file = tempfile::NamedTempFile::new_in(folder)?;
    file.write_all(&serde_json::to_vec(lease)?)?;
    // Windows refuses a replace for a moment while another reader or a scanner has the old file
    // open; the change is under the lock, so trying again is safe.
    for _ in 0..40 {
        match file.persist(path) {
            Ok(_) => return Ok(()),
            Err(error) if error.error.kind() == std::io::ErrorKind::PermissionDenied && cfg!(windows) => {
                file = error.file;
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(error) => return Err(error.error.into()),
        }
    }
    bail!("the lease file stayed locked")
}

/// Runs `change` under the cross-process lock and writes what it returns.
fn change(home: &Path, change: impl FnOnce(Lease) -> Result<Option<Lease>>) -> Result<Lease> {
    let path = path(home);
    super::private_dir(path.parent().expect("lease path has a folder"))?;
    let lock = super::lock_file(&path.with_extension("lock"))?;
    let current = read(&path);
    let next = match change(current.clone())? {
        Some(mut next) => { next.epoch = current.epoch + 1; next.since = now(); write(&path, &next)?; next }
        None => current,
    };
    drop(lock);
    Ok(next)
}

pub fn get(home: &Path) -> Lease { read(&path(home)) }

/// Write input only while this exact acquisition still owns the lease.
pub fn while_held(home: &Path, viewer: &str, epoch: u64, write: impl FnOnce() -> Result<()>) -> Result<()> {
    let path = path(home);
    let _lock = super::lock_file(&path.with_extension("lock"))?;
    let lease = read(&path);
    if lease.epoch == epoch && lease.held_by(viewer) {
        write()?;
    }
    Ok(())
}

/// The lease epoch while the agent may drive `home`'s screen; refused while a person holds it
/// (or the lease is unreadable). Work admitted here is bound to this one acquisition.
pub fn agent_epoch(home: &Path) -> Result<u64> {
    let lease = get(home);
    if lease.human() { bail!("A human holds the screen"); }
    Ok(lease.epoch)
}

/// Runs `write` only while the agent still holds the lease at exactly `epoch`, under the lease
/// lock: a takeover claimed after admission (even one handed back since) makes the work stale
/// and nothing is written. Returns whether `write` ran.
pub fn while_agent_epoch(home: &Path, epoch: u64, write: impl FnOnce() -> Result<()>) -> Result<bool> {
    let path = path(home);
    super::private_dir(path.parent().expect("lease path has a folder"))?;
    let _lock = super::lock_file(&path.with_extension("lock"))?;
    let lease = read(&path);
    if lease.human() || lease.epoch != epoch { return Ok(false); }
    write()?;
    Ok(true)
}

/// Claims one retirement of `home`'s screen while the agent still holds the lease at `epoch`:
/// under the lease lock it hands the lease back to the agent at a new epoch and runs `stop`.
/// A takeover claimed before this call makes the retirement stale and nothing runs; returns
/// whether it ran.
pub fn retire_observed(home: &Path, epoch: u64, stop: impl FnOnce() -> Result<()>) -> Result<bool> {
    let path = path(home);
    super::private_dir(path.parent().expect("lease path has a folder"))?;
    let _lock = super::lock_file(&path.with_extension("lock"))?;
    let lease = read(&path);
    if lease.human() || lease.epoch != epoch { return Ok(false); }
    let next = Lease { epoch: lease.epoch + 1, ..Lease::default() };
    write(&path, &next)?;
    stop()?;
    Ok(true)
}

/// Take over: this viewer gets control. Refused while another viewer holds it.
pub fn acquire(home: &Path, viewer: &str, reason: &str) -> Result<Lease> {
    if viewer.trim().is_empty() { bail!("a viewer id is required"); }
    change(home, |lease| {
        if lease.held_by(viewer) { return Ok(None); }
        if lease.human() { bail!("Another viewer is in control"); }
        Ok(Some(Lease { holder: HUMAN.into(), viewer_id: Some(viewer.into()), reason: reason.into(), ..Lease::default() }))
    })
}

/// Hand back: control returns to the agent. Only the holder may release, unless `force` (a viewer
/// that is gone, or a corrupt file).
pub fn release(home: &Path, viewer: &str, force: bool) -> Result<Lease> {
    change(home, |lease| {
        if !lease.human() { return Ok(None); }
        if !force && !lease.held_by(viewer) { bail!("Only the viewer in control can hand back"); }
        Ok(Some(Lease::default()))
    })
}

/// Release a completed takeover after its view closed, if the same acquisition is still active.
pub fn release_after_close(home: &Path, viewer: &str, epoch: u64) -> Result<Lease> {
    release_observed(home, viewer, epoch, false)
}

/// Hand back the acquisition shown in a live pane. Force overrides ownership,
/// never the epoch. A stale action returns the current lease for the next view.
pub fn release_observed(home: &Path, viewer: &str, epoch: u64, force: bool) -> Result<Lease> {
    change(home, |lease| {
        let allowed = lease.human() && (force || lease.held_by(viewer));
        Ok((lease.epoch == epoch && allowed).then(Lease::default))
    })
}
