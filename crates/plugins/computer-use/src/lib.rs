//! Optional computer-use plugin: the `computer_use` tool and its per-session driver cache.
//!
//! The plugin owns the tool (schema, arguments, capture and input encoding) and the cached
//! driver of each session; core owns the screen transport, the lease and approval. Every call is
//! admitted under the core's lease epoch, so input whose handshake outlives a takeover (even one
//! handed back since) is refused by the core, and a retirement claimed after a takeover is
//! refused too. The route a session drives is stated by the caller, never read from punctuation
//! in the session or task name, so a user-controlled device stays connected.
use anyhow::{Context, Result, bail, ensure};
use base64::Engine as _;
use mercury_engine::bot_desktop::{Desktop, lease, retire_screen, rfb};
use mercury_engine::plugin_tools::Tool;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::{SystemTime, UNIX_EPOCH},
};

pub const TOOL: &str = "computer_use";
const DEFAULT_IDLE_STOP_MINUTES: f64 = 30.0;
const MAX_TEXT: usize = 1000;
const SWEEP_SECONDS: u64 = 60;

/// The plugin's tool as the engine registers it.
pub struct ComputerUse;

impl Tool for ComputerUse {
    fn name(&self) -> &str { TOOL }
    fn viewer_opened(&self, profile: &Path, session: &str) {
        viewer_opened(profile, session);
    }
    fn viewer_detached(&self, profile: &Path, session: &str, close: bool) -> Option<Box<dyn FnOnce() + Send>> {
        if !viewer_detached(profile, session, close) || !close { return None; }
        let profile = profile.to_owned();
        let session = session.to_owned();
        Some(Box::new(move || finish_close(&profile, &session)))
    }
    fn shutdown(&self) { stop_all(); }
    fn spec(&self) -> Value { spec() }
    fn mutates(&self, args: &Value) -> bool { mutates(args) }
    fn invoke(&self, args: &Value, profile: &Path, session: Option<&str>) -> Result<Value> {
        invoke(args, profile, session)
    }
}

/// OpenAI-compatible schema for the `computer_use` tool.
pub fn spec() -> Value {
    json!({"type":"function","function":{
        "name":TOOL,
        "description":"Drive this profile's bot screen while the agent holds it: capture a JPEG screenshot, click a point, type ASCII text or press a named key. Every action is refused while a person holds the screen, and an unused session retires the screen after the profile's bot_desktop.idle_stop_minutes window.",
        "parameters":{"type":"object","additionalProperties":false,"properties":{
            "action":{"type":"string","enum":["capture","click","type","key"],"description":"capture, click, type or key"},
            "x":{"type":"integer","minimum":0,"maximum":8191,"description":"click: column in screen pixels"},
            "y":{"type":"integer","minimum":0,"maximum":8191,"description":"click: row in screen pixels"},
            "button":{"type":"string","enum":["left","right","middle"],"description":"click: mouse button, left by default"},
            "text":{"type":"string","maxLength":1000,"description":"type: printable ASCII text"},
            "key":{"type":"string","enum":["enter","tab","escape","backspace","delete","up","down","left","right","home","end"],"description":"key: named key to press"}
        },"required":["action"]}
    }})
}

/// Whether an action changes the screen (capture only reads it).
pub fn mutates(args: &Value) -> bool { args["action"].as_str() != Some("capture") }

/// Seconds this profile's bot screen may stay unused by a computer-use session before the
/// session retires it: `bot_desktop.idle_stop_minutes` in `config.yaml` (default 30; 0, a
/// negative number, infinity or NaN means never, and an unreadable value uses the default).
pub fn idle_stop_seconds(profile: &Path) -> f64 {
    let minutes = std::fs::read(profile.join("config.yaml"))
        .ok()
        .and_then(|bytes| serde_yaml::from_slice::<serde_yaml::Value>(&bytes).ok())
        .and_then(|settings| {
            let value = &settings["bot_desktop"]["idle_stop_minutes"];
            value.as_f64().or_else(|| value.as_str()?.trim().parse::<f64>().ok())
        })
        .unwrap_or(DEFAULT_IDLE_STOP_MINUTES);
    let seconds = minutes * 60.0;
    if seconds.is_finite() { seconds.max(0.0) } else { 0.0 }
}

/// Which computer a computer-use session drives.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Route {
    /// The bot's own screen, governed by its profile's idle window.
    Screen,
    /// The user's own computer, reached through a device task. Its own watchdog ends it; this
    /// machine's screen window never applies.
    Device(String),
}

impl Route {
    /// The session part of the registry key: `id` for a screen, `id#task` for a device.
    pub fn scoped(&self, session: &str) -> String {
        match self {
            Route::Screen => session.to_owned(),
            Route::Device(task) => format!("{session}#{task}"),
        }
    }

    pub fn device(&self) -> bool { matches!(self, Route::Device(_)) }
}

/// The core's answer about who may act on a profile right now.
pub trait Policy: Send + Sync {
    /// The lease epoch while the agent may act on `profile`; `None` while a person holds it.
    fn agent_epoch(&self, profile: &Path) -> Option<u64>;
}

struct LeasePolicy;

impl Policy for LeasePolicy {
    fn agent_epoch(&self, profile: &Path) -> Option<u64> { lease::agent_epoch(profile).ok() }
}

/// One profile's driver. `stop` retires the profile's screen only while the agent still holds
/// the lease at `epoch` (core enforces it under the lease lock), and returns whether it did:
/// a stale retirement leaves the entry live.
pub trait Driver: Send + Sync {
    fn stop(&self, profile: &Path, epoch: u64) -> bool;
}

struct ScreenDriver;

impl Driver for ScreenDriver {
    fn stop(&self, profile: &Path, epoch: u64) -> bool {
        matches!(retire_screen(profile, epoch), Ok(true))
    }
}

struct Entry {
    route: Route,
    profile: PathBuf,
    driver: Arc<dyn Driver>,
    idle_limit: f64,
    last_used: f64,
    in_flight: usize,
    pending_stop: bool,
    /// The lease epoch the session's latest call was admitted under (and its retirements use).
    epoch: u64,
}

impl Entry {
    fn idle_due(&self, now: f64) -> bool { self.idle_limit > 0.0 && now - self.last_used >= self.idle_limit }
}

type Clock = dyn Fn() -> f64 + Send + Sync;

type Key = (String, Route, PathBuf);

#[derive(Default)]
struct Registry {
    entries: BTreeMap<Key, Entry>,
    // A chat can already have viewers when it first calls the tool.
    viewers: BTreeSet<Key>,
}

/// The cached computer-use drivers, keyed by session, route and profile.
pub struct Backends {
    registry: Mutex<Registry>,
    clock: Box<Clock>,
    policy: Arc<dyn Policy>,
}

fn system_seconds() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

fn scope_key(session: &str, route: &Route, profile: &Path) -> Key {
    (session.to_owned(), route.clone(), profile.to_owned())
}

impl Backends {
    /// A registry on the system clock, asking `policy` who may act.
    pub fn with_policy(policy: Arc<dyn Policy>) -> Self {
        Self { registry: Mutex::default(), clock: Box::new(system_seconds), policy }
    }

    /// A registry on a supplied clock, in seconds.
    pub fn at(policy: Arc<dyn Policy>, clock: impl Fn() -> f64 + Send + Sync + 'static) -> Self {
        Self { registry: Mutex::default(), clock: Box::new(clock), policy }
    }

    fn now(&self) -> f64 { (self.clock)() }

    fn lock(&self) -> std::sync::MutexGuard<'_, Registry> { self.registry.lock().unwrap() }

    /// Record the driver for one session unless it already has one; returns the cached driver. A
    /// bot-screen session's idle window is the profile's (`idle_limit`, seconds; 0 = never); a
    /// user-device session has none.
    pub fn install(&self, session: &str, route: Route, profile: &Path, idle_limit: f64, epoch: u64, driver: Arc<dyn Driver>) -> Arc<dyn Driver> {
        let entries = &mut self.lock().entries;
        let key = scope_key(session, &route, profile);
        if let Some(entry) = entries.get(&key) {
            return entry.driver.clone();
        }
        let idle_limit = if route.device() { 0.0 } else { idle_limit };
        entries.insert(key, Entry {
            route,
            profile: profile.to_owned(),
            driver: driver.clone(),
            idle_limit,
            last_used: self.now(),
            in_flight: 0,
            pending_stop: false,
            epoch,
        });
        driver
    }

    /// Admit one call admitted under the core's `epoch`. The guard holds the session until it
    /// drops, so an idle sweep or a viewer close during the call defers retirement to the drop.
    pub fn call(&self, session: &str, route: &Route, profile: &Path, epoch: u64) -> Option<Call<'_>> {
        let entries = &mut self.lock().entries;
        let key = scope_key(session, route, profile);
        let entry = entries.get_mut(&key)?;
        entry.in_flight += 1;
        entry.last_used = self.now();
        entry.epoch = epoch;
        Some(Call { backends: self, key })
    }

    /// A viewer attached to `(profile, session)`: it is use, and it cancels any idle stop that
    /// was waiting. Only a bot screen has viewers here; a device keeps its own watchdog.
    pub fn reopen_viewer(&self, profile: &Path, session: &str) -> usize {
        let key = scope_key(session, &Route::Screen, profile);
        let now = self.now();
        let mut registry = self.lock();
        registry.viewers.insert(key.clone());
        let Some(entry) = registry.entries.get_mut(&key) else { return 0 };
        entry.last_used = now;
        entry.pending_stop = false;
        1
    }

    // Mark the last detach under the gateway's peer lock. A reconnect can then
    // cancel a queued stop before the blocking part of teardown runs.
    fn detach(&self, profile: &Path, session: &str, stop: bool) -> bool {
        let key = scope_key(session, &Route::Screen, profile);
        let mut registry = self.lock();
        registry.viewers.remove(&key);
        let Some(entry) = registry.entries.get_mut(&key) else { return false };
        entry.last_used = self.now();
        entry.pending_stop = stop;
        true
    }

    fn finish_close(&self, profile: &Path, session: &str) {
        let key = scope_key(session, &Route::Screen, profile);
        let entries = &mut self.lock().entries;
        let Some(entry) = entries.get_mut(&key) else { return };
        if !entry.pending_stop || entry.in_flight > 0 { return; }
        let Some(epoch) = self.policy.agent_epoch(profile) else { return };
        self.retire_locked(entries, &key, epoch);
    }

    #[cfg(test)]
    fn close_viewer(&self, profile: &Path, session: &str) -> usize {
        if !self.detach(profile, session, true) { return 0; }
        self.finish_close(profile, session);
        1
    }

    /// Removes one entry and retires its driver when no other session shares it. `stop` is
    /// called with the registry locked, so a reopen racing a retirement is ordered either
    /// before it (and cancels it) or after it (and starts a new entry). A refused (stale)
    /// retirement keeps the entry live and binds it to the lease the agent holds now.
    fn retire_locked(&self, entries: &mut BTreeMap<Key, Entry>, key: &Key, epoch: u64) -> bool {
        let Some(entry) = entries.get(key) else { return false };
        let shared = entries.iter().any(|(other_key, other)| other_key != key && Arc::ptr_eq(&other.driver, &entry.driver));
        if shared {
            entries.remove(key);
            return true;
        }
        let profile = entry.profile.clone();
        let driver = entry.driver.clone();
        if driver.stop(&profile, epoch) {
            entries.remove(key);
            true
        } else {
            if let Some(kept) = entries.get_mut(key) {
                // A stale lease cannot cancel a final close. Reopening the viewer can.
                kept.epoch = self.policy.agent_epoch(&profile).unwrap_or(epoch);
            }
            false
        }
    }

    /// Retire idle screens and retry final closes deferred while a person held control, on a
    /// fresh decision epoch. A driver with a call in flight is marked and retired when that call
    /// settles; a user device is never due, and a screen a person holds stays.
    pub fn sweep(&self) -> Vec<String> {
        let now = self.now();
        let mut released = Vec::new();
        let Registry { entries, viewers } = &mut *self.lock();
        let due: Vec<Key> = entries.iter()
            .filter(|(key, entry)| !entry.route.device() && !viewers.contains(*key) && (entry.pending_stop || entry.idle_due(now)))
            .map(|(key, _)| key.clone())
            .collect();
        for key in due {
            let Some(entry) = entries.get(&key) else { continue };
            let Some(epoch) = self.policy.agent_epoch(&entry.profile) else { continue };
            if entry.in_flight > 0 {
                if let Some(entry) = entries.get_mut(&key) { entry.pending_stop = true; }
                continue;
            }
            if let Some(entry) = entries.get_mut(&key) { entry.epoch = epoch; }
            if self.retire_locked(entries, &key, epoch) {
                released.push(format!("{}@{}", key.0, key.2.display()));
            }
        }
        released
    }

    /// Stop every cached screen now (shutdown). Each runs under its own profile and on a fresh
    /// lease decision, so a screen a person holds at shutdown is left alone.
    pub fn shutdown(&self) {
        let entries = &mut self.lock().entries;
        let keys: Vec<Key> = entries.keys().cloned().collect();
        for key in keys {
            let Some(entry) = entries.get(&key) else { continue };
            if entry.route.device() { continue }
            let Some(epoch) = self.policy.agent_epoch(&entry.profile) else { continue };
            self.retire_locked(entries, &key, epoch);
        }
    }
}

/// One admitted call. Dropping it updates the session's last use and runs any retirement that was
/// waiting for it, under the profile the session was installed from and the lease epoch the call
/// was admitted under: a takeover while the call ran makes that retirement stale.
pub struct Call<'a> {
    backends: &'a Backends,
    key: Key,
}

impl Drop for Call<'_> {
    fn drop(&mut self) {
        let Registry { entries, viewers } = &mut *self.backends.lock();
        let now = self.backends.now();
        let Some(entry) = entries.get_mut(&self.key) else { return };
        // Judged on the idle time behind this call, before the settlement stamps a fresh use.
        let idle = entry.idle_due(now);
        entry.in_flight = entry.in_flight.saturating_sub(1);
        entry.last_used = now;
        let due = entry.in_flight == 0 && !viewers.contains(&self.key) && (entry.pending_stop || idle);
        if !due { return; }
        let epoch = entry.epoch;
        self.backends.retire_locked(entries, &self.key, epoch);
    }
}

struct State {
    backends: Backends,
    drivers: Mutex<BTreeMap<PathBuf, Arc<dyn Driver>>>,
}

fn state() -> &'static State {
    static STATE: OnceLock<State> = OnceLock::new();
    STATE.get_or_init(|| State { backends: Backends::with_policy(Arc::new(LeasePolicy)), drivers: Mutex::new(BTreeMap::new()) })
}

/// The one shared driver for each profile, so sessions of one profile share its bot screen.
fn driver(profile: &Path) -> Arc<dyn Driver> {
    let mut drivers = state().drivers.lock().unwrap();
    drivers.entry(profile.to_owned()).or_insert_with(|| Arc::new(ScreenDriver)).clone()
}

/// One process-wide sweep loop that retires idle sessions. The loop sleeps between sweeps, so the
/// spawn and the sleep are an OS boundary no fixture can watch.
#[cfg_attr(test, mutants::skip)]
fn sweeper_once() {
    static STARTED: OnceLock<()> = OnceLock::new();
    let _ = STARTED.get_or_init(|| {
        if let Err(error) = std::thread::Builder::new().name("computer-use-idle".into()).spawn(|| loop {
            std::thread::sleep(std::time::Duration::from_secs(SWEEP_SECONDS));
            state().backends.sweep();
        }) {
            eprintln!("computer_use idle sweep thread failed to start: {error}");
        }
    });
}

/// A viewer attached to `profile`'s `session`: use, cancelling a pending idle stop.
pub fn viewer_opened(profile: &Path, session: &str) -> usize {
    state().backends.reopen_viewer(profile, session)
}

/// A temporary disconnect restarts the idle timer. A final close also queues retirement.
pub fn viewer_detached(profile: &Path, session: &str, stop: bool) -> bool {
    state().backends.detach(profile, session, stop)
}

/// Only a close that has not been superseded by a new viewer may stop the driver.
pub fn finish_close(profile: &Path, session: &str) {
    state().backends.finish_close(profile, session);
}

#[cfg(test)]
fn viewer_closed(profile: &Path, session: &str) -> usize {
    state().backends.close_viewer(profile, session)
}

/// Stop every cached screen now (gateway teardown), under each profile's fresh lease decision:
/// a screen a person holds is left alone and a user device is never stopped.
pub fn stop_all() {
    state().backends.shutdown();
}

#[cfg(test)]
fn backends() -> &'static Backends { &state().backends }

/// Run one `computer_use` action under the session's cached backend. Core admits the call (the
/// lease epoch) and refuses a stale input or retirement; the plugin validates and encodes the
/// action.
pub fn invoke(args: &Value, profile: &Path, session: Option<&str>) -> Result<Value> {
    let action = args["action"].as_str().unwrap_or_default();
    let epoch = lease::agent_epoch(profile).context("a person holds the screen")?;
    let session = session.unwrap_or("");
    let backends = &state().backends;
    backends.install(session, Route::Screen, profile, idle_stop_seconds(profile), epoch, driver(profile));
    let _call = backends.call(session, &Route::Screen, profile, epoch).context("computer use session is not installed")?;
    sweeper_once();
    let desktop = Desktop::new(profile, "");
    match action {
        "capture" => capture(&desktop),
        "click" => click(&desktop, epoch, args),
        "type" => type_text(&desktop, epoch, args),
        "key" => key(&desktop, epoch, args),
        other => bail!("Unknown computer_use action: {other}"),
    }
}

/// Writes one action's input only while the lease the call was admitted under still holds.
fn send(desktop: &Desktop, epoch: u64, bytes: &[u8]) -> Result<()> {
    let sent = desktop.send_input_observed(epoch, bytes)?;
    ensure!(sent, "Screen control changed during the action; the input was not sent");
    Ok(())
}

fn capture(desktop: &Desktop) -> Result<Value> {
    let jpeg = desktop.screenshot()?.context("The bot screen is not running or is held by a person")?;
    Ok(screenshot_result(&jpeg))
}

fn screenshot_result(jpeg: &[u8]) -> Value {
    let data = base64::engine::general_purpose::STANDARD.encode(jpeg);
    json!({"content":[{"type":"image","mimeType":"image/jpeg","data":data}],
        "structuredContent":{"ok":true,"action":"capture"}})
}

fn point(args: &Value) -> Result<(u16, u16)> {
    let x = args["x"].as_u64().context("click needs x as a screen column")?;
    let y = args["y"].as_u64().context("click needs y as a screen row")?;
    ensure!(x <= u64::from(u16::MAX) && y <= u64::from(u16::MAX), "click point is outside the screen");
    Ok((x as u16, y as u16))
}

fn button(args: &Value) -> Result<u8> {
    match args["button"].as_str().unwrap_or("left") {
        "left" => Ok(1),
        "middle" => Ok(2),
        "right" => Ok(4),
        other => bail!("Unknown mouse button: {other}"),
    }
}

fn click_bytes(args: &Value) -> Result<(u16, u16, Vec<u8>)> {
    let (x, y) = point(args)?;
    let mask = button(args)?;
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&rfb::pointer(0, x, y));
    bytes.extend_from_slice(&rfb::pointer(mask, x, y));
    bytes.extend_from_slice(&rfb::pointer(0, x, y));
    Ok((x, y, bytes))
}

fn click(desktop: &Desktop, epoch: u64, args: &Value) -> Result<Value> {
    let (x, y, bytes) = click_bytes(args)?;
    send(desktop, epoch, &bytes)?;
    Ok(json!({"ok":true,"action":"click","x":x,"y":y}))
}

fn keycode(name: &str) -> Result<u32> {
    Ok(match name {
        "enter" => 0xff0d,
        "tab" => 0xff09,
        "escape" => 0xff1b,
        "backspace" => 0xff08,
        "delete" => 0xffff,
        "up" => 0xff52,
        "down" => 0xff54,
        "left" => 0xff51,
        "right" => 0xff53,
        "home" => 0xff50,
        "end" => 0xff57,
        other => bail!("Unknown key: {other}"),
    })
}

fn keysym(character: char) -> Result<u32> {
    match character {
        '\n' => Ok(0xff0d),
        '\t' => Ok(0xff09),
        c if (' '..='~').contains(&c) => Ok(c as u32),
        other => bail!("type supports printable ASCII only, not {other:?}"),
    }
}

fn type_bytes(text: &str) -> Result<Vec<u8>> {
    ensure!(!text.is_empty() && text.chars().count() <= MAX_TEXT, "type needs 1 to {MAX_TEXT} characters");
    let mut bytes = Vec::new();
    for character in text.chars() {
        let symbol = keysym(character)?;
        bytes.extend_from_slice(&rfb::key(true, symbol));
        bytes.extend_from_slice(&rfb::key(false, symbol));
    }
    Ok(bytes)
}

fn type_text(desktop: &Desktop, epoch: u64, args: &Value) -> Result<Value> {
    let text = args["text"].as_str().context("type needs text")?;
    let bytes = type_bytes(text)?;
    send(desktop, epoch, &bytes)?;
    Ok(json!({"ok":true,"action":"type","characters":text.chars().count()}))
}

fn key_bytes(args: &Value) -> Result<(String, Vec<u8>)> {
    let name = args["key"].as_str().context("key needs a named key")?.to_owned();
    let symbol = keycode(&name)?;
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&rfb::key(true, symbol));
    bytes.extend_from_slice(&rfb::key(false, symbol));
    Ok((name, bytes))
}

fn key(desktop: &Desktop, epoch: u64, args: &Value) -> Result<Value> {
    let (name, bytes) = key_bytes(args)?;
    send(desktop, epoch, &bytes)?;
    Ok(json!({"ok":true,"action":"key","key":name}))
}

#[cfg(test)]
mod tests;

#[cfg(any(test, feature = "browser"))]
pub(crate) mod page;
#[cfg(any(test, feature = "browser"))]
pub mod vault_fill;

#[cfg(any(test, feature = "browser"))]
pub use browser::Browser;


/// The optional sandboxed-browser tool: this profile's own headless browser, with logins filled
/// from the profile's vault.
///
/// Core owns the decision: every call admits a [`mercury_engine::machine_access`] scope bound to
/// the sandbox machine, this profile, the conversation and the action (read for a navigation,
/// watch for a screenshot, vault-use for a login fill, drive for a download). A revocation or a
/// takeover claimed before the call refuses it, and one claimed during a fill stops the input.
///
/// A fill's password and one-time code never enter a tool result, a log or an attachment: the
/// result carries the origin and counts alone, a screenshot is refused while a fill is on the
/// page, and later page titles and download names are masked with the forms the vault broker
/// named. The sandbox is a separate headless process with its own user-data directory under the
/// profile's `browser-sandbox/` folder; when no browser can be started the target is unavailable
/// and the operation is refused without touching the host desktop.
#[cfg(any(test, feature = "browser"))]
pub mod browser {
    use anyhow::{Context, Result, ensure};
    use mercury_engine::machine_access::{Action as Permission, Lease, Scope, admit, observe, reconnect, release, revoke};
    use mercury_engine::plugin_tools::{Access, Tool};
    use crate::vault_fill::{fill, mask, normalize_origin};
    use serde_json::{Value, json};
    use std::{
        collections::BTreeMap,
        path::{Path, PathBuf},
        sync::{Mutex, OnceLock},
        time::{Duration, SystemTime, UNIX_EPOCH},
    };

    /// How long one download may take before the call gives up on it.
    const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30);
    /// How long a sandboxed browser may take to publish its debugging port.
    const READY_TIMEOUT: Duration = Duration::from_secs(15);

    /// The named machine a browser call acts on: this profile's sandboxed browser.
    pub const MACHINE: &str = "sandbox-browser";
    pub const TOOL: &str = "browser";

    /// The four things the tool does.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Op {
        Navigate,
        Screenshot,
        FillLogin,
        Download,
    }

    impl Op {
        pub fn parse(name: &str) -> Option<Self> {
            match name {
                "navigate" => Some(Self::Navigate),
                "screenshot" => Some(Self::Screenshot),
                "fill_login" => Some(Self::FillLogin),
                "download" => Some(Self::Download),
                _ => None,
            }
        }

        pub fn name(&self) -> &'static str {
            match self {
                Self::Navigate => "navigate",
                Self::Screenshot => "screenshot",
                Self::FillLogin => "fill_login",
                Self::Download => "download",
            }
        }

        /// The machine permission this action needs: reading a page, watching it, using the
        /// vault, or driving the browser.
        pub fn permission(&self) -> Permission {
            match self {
                Self::Navigate => Permission::Read,
                Self::Screenshot => Permission::Watch,
                Self::FillLogin => Permission::VaultUse,
                Self::Download => Permission::Drive,
            }
        }

        /// Whether the action changes anything: a screenshot only looks at the sandbox.
        pub fn mutates(&self) -> bool {
            !matches!(self, Self::Screenshot)
        }
    }

    fn op(args: &Value) -> Result<Op> {
        let name = args.get("action").and_then(Value::as_str).context("browser needs an action")?;
        Op::parse(name).with_context(|| format!("Unknown browser action: {name}"))
    }

    /// OpenAI-compatible schema for the `browser` tool.
    pub fn spec() -> Value {
        json!({"type":"function","function":{
            "name":TOOL,
            "description":"Use this profile's sandboxed browser. Actions: navigate opens an http or https address and reports its origin and title; screenshot captures the page as an image; fill_login fills a saved login for the page's origin (or a named origin) without returning its secret; download saves a file into the session's sandbox folder and reports its name and size.",
            "parameters":{"type":"object","additionalProperties":false,"properties":{
                "action":{"type":"string","enum":["navigate","screenshot","fill_login","download"],"description":"navigate, screenshot, fill_login or download"},
                "url":{"type":"string","description":"navigate: the http or https address to open; download: the file's address"},
                "origin":{"type":"string","description":"fill_login: the saved login's origin; the current page's origin when omitted"}
            },"required":["action"]}
        }})
    }

    /// Whether these arguments change anything the person should be asked about.
    pub fn mutates(args: &Value) -> bool {
        op(args).map(|action| action.mutates()).unwrap_or(false)
    }

    /// Whether this profile allows unattended (standing) access for the browser tool.
    pub fn unattended(profile: &Path) -> bool {
        crate::page::unattended(profile)
    }

    /// The plugin's browser tool as the engine registers it.
    pub struct Browser;

    impl Tool for Browser {
        fn name(&self) -> &str {
            TOOL
        }
        fn spec(&self) -> Value {
            spec()
        }
        fn mutates(&self, args: &Value) -> bool {
            mutates(args)
        }
        fn access(&self, args: &Value) -> Option<Access> {
            op(args).ok().map(|action| Access { machine: MACHINE.to_owned(), action: action.permission() })
        }
        fn unattended(&self, profile: &Path) -> bool {
            unattended(profile)
        }
        fn viewer_detached(&self, profile: &Path, session: &str, close: bool) -> Option<Box<dyn FnOnce() + Send>> {
            if !close {
                return None;
            }
            let (profile, session) = (profile.to_owned(), session.to_owned());
            Some(Box::new(move || {
                let _ = reconnect(&profile, &session);
                stop_session(&profile, &session);
            }))
        }
        fn shutdown(&self) {
            stop_all();
        }
        fn invoke(&self, args: &Value, profile: &Path, session: Option<&str>) -> Result<Value> {
            invoke(args, profile, session)
        }
    }

    type Key = (PathBuf, String);

    pub(crate) fn sessions() -> &'static Mutex<BTreeMap<Key, crate::page::Session>> {
        static SESSIONS: OnceLock<Mutex<BTreeMap<Key, crate::page::Session>>> = OnceLock::new();
        SESSIONS.get_or_init(|| Mutex::new(BTreeMap::new()))
    }

    /// The directory name of one session's sandbox: readable, plus a hash so two session names
    /// that sanitize alike never share a browser profile.
    pub fn sandbox_name(session: &str) -> String {
        let mut hash: u64 = 0xcbf29ce484222325;
        for byte in session.as_bytes() {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        let prefix: String = session.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).take(24).collect();
        format!("{prefix}-{hash:016x}")
    }

    /// Run `run` against `session`'s sandbox browser, starting one under the profile's
    /// `browser-sandbox/` folder on first use.
    pub(crate) fn with_session<T>(profile: &Path, session: &str, lease: &Lease, run: impl FnOnce(&mut crate::page::Session) -> Result<T>) -> Result<T> {
        let key = (profile.to_owned(), session.to_owned());
        let mut map = sessions().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        ensure!(still_current(profile, lease)?, "The browser permission changed while waiting for the sandbox");
        if !map.contains_key(&key) {
            let root = profile.join("browser-sandbox").join(sandbox_name(session));
            let launched = crate::page::launch(profile, &root, READY_TIMEOUT)?;
            ensure!(still_current(profile, lease)?, "The browser permission changed during sandbox launch");
            map.insert(key.clone(), launched);
        }
        let browser = map.get_mut(&key).context("the sandbox session vanished")?;
        run(browser)
    }

    /// Stop one session's sandbox browser (its profile folder stays until the next start clears it).
    pub fn stop_session(profile: &Path, session: &str) {
        let key = (profile.to_owned(), session.to_owned());
        sessions().lock().unwrap_or_else(|poisoned| poisoned.into_inner()).remove(&key);
    }

    /// Stop every sandbox browser now (gateway teardown or the integration being switched off) and
    /// close the sandbox machine's outstanding decisions in each profile that had a sandbox: no
    /// driver and no admission outlives a teardown. Another machine's decisions are untouched.
    pub fn stop_all() {
        let mut map = sessions().lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let profiles: std::collections::BTreeSet<PathBuf> = map.keys().map(|(profile, _)| profile.clone()).collect();
        map.clear();
        drop(map);
        for profile in profiles {
            let _ = revoke(&profile, MACHINE);
        }
    }

    fn now_seconds() -> i64 {
        SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_secs() as i64)
    }

    fn url_arg(args: &Value) -> Result<&str> {
        args.get("url")
            .and_then(Value::as_str)
            .filter(|url| !url.trim().is_empty())
            .context("browser needs a url")
    }

    /// Whether the admitted lease is still current: false once a denial, revocation, reconnect,
    /// takeover or hand back landed after admission.
    fn still_current(profile: &Path, lease: &Lease) -> Result<bool> {
        observe(profile, lease, || Ok(()))
    }

    /// Admit the call's machine scope, run the action and release the admission.
    pub fn invoke(args: &Value, profile: &Path, session: Option<&str>) -> Result<Value> {
        let action = op(args)?;
        let session = session.unwrap_or("");
        let scope = Scope::new(MACHINE, session, action.permission());
        let lease = admit(profile, &scope)?;
        let outcome = act(action, args, profile, session, &lease);
        let _ = release(profile, &lease);
        outcome
    }

    fn act(action: Op, args: &Value, profile: &Path, session: &str, lease: &Lease) -> Result<Value> {
        match action {
            Op::Navigate => {
                let url = url_arg(args)?;
                let origin = normalize_origin(url)?;
                let (info, masks) = with_session(profile, session, lease, |browser| browser.navigate(url, &origin))?;
                let title = mask(&masks, &info.title);
                Ok(json!({"ok": true, "action": Op::Navigate.name(), "origin": info.origin, "title": title}))
            }
            Op::Screenshot => {
                let data = with_session(profile, session, lease, |browser| browser.screenshot())?;
                Ok(json!({
                    "content": [{"type": "image", "mimeType": "image/png", "data": data}],
                    "structuredContent": {"ok": true, "action": Op::Screenshot.name()},
                }))
            }
            Op::FillLogin => {
                let summary = with_session(profile, session, lease, |browser| {
                    let origin = match args.get("origin").and_then(Value::as_str) {
                        Some(origin) => normalize_origin(origin)?,
                        None => browser.origin().to_owned(),
                    };
                    ensure!(!origin.is_empty(), "fill_login needs an origin before the first navigation");
                    let fill = fill(profile, &origin, now_seconds())?;
                    let script = crate::page::fill_script(fill.identifier(), fill.secret(), fill.otp());
                    // The page write is the input: it runs inside the admission, so a revocation
                    // or takeover claimed meanwhile leaves the page untouched.
                    let mut problem = None;
                    let ran = observe(profile, lease, || {
                        if let Err(error) = browser.fill_login(&script, fill.fields(), fill.masks()) {
                            problem = Some(error);
                        }
                        Ok(())
                    })?;
                    ensure!(ran, "The permission to use the vault changed during the fill; nothing was filled");
                    if let Some(error) = problem {
                        return Err(error);
                    }
                    Ok(fill.summary())
                })?;
                let mut result = summary;
                result["ok"] = json!(true);
                result["action"] = json!(Op::FillLogin.name());
                Ok(result)
            }
            Op::Download => {
                let url = url_arg(args)?;
                normalize_origin(url)?;
                let (name, bytes, masks) = with_session(profile, session, lease, |browser| browser.download(url, DOWNLOAD_TIMEOUT))?;
                Ok(json!({"ok": true, "action": Op::Download.name(), "file": mask(&masks, &name), "bytes": bytes}))
            }
        }
    }
}

