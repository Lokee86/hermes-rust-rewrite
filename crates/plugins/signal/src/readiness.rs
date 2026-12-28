//! Whether one operator-linked signal-cli device can receive, and what to do when it cannot.
//!
//! A [`Link`] owns the only receive stream for its device. It never starts a daemon, links an
//! account or reads a message: the daemon hands each message out once, so every byte goes to the
//! caller's sink. Statuses carry no phone number, account ID or message text.
use anyhow::{Context, Result, ensure};
use reqwest::{Client, Response, StatusCode, Url, header, redirect};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    fmt,
    hash::{BuildHasher, Hasher, RandomState},
    net::IpAddr,
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::{Notify, mpsc, watch},
    task::JoinHandle,
    time::{Instant, sleep, sleep_until, timeout},
};
use uuid::Uuid;

pub(crate) mod profile;
mod receive;
pub use receive::Incoming;

const MAX_REPLY: usize = 256 * 1024;
/// The first release with both event replay and caller-chosen send timestamps.
const MIN_PATCH: u64 = 10;

/// A private daemon and the linked account selected on it.
#[derive(Clone)]
pub struct Device {
    endpoint: Url,
    aci: Uuid,
}

impl Device {
    /// `endpoint` is the daemon's loopback HTTP address and `aci` the account's service ID.
    pub fn new(endpoint: &str, aci: &str) -> Result<Self> {
        let endpoint = Url::parse(endpoint).context("Enter the signal-cli address as a URL")?;
        let host = endpoint.host_str().unwrap_or_default();
        let loopback = host == "localhost"
            || host
                .trim_matches(['[', ']'])
                .parse::<IpAddr>()
                .is_ok_and(|ip| ip.is_loopback());
        ensure!(
            endpoint.scheme() == "http" && loopback,
            "Use an http:// address on this computer for signal-cli"
        );
        ensure!(
            endpoint.path() == "/"
                && endpoint.query().is_none()
                && endpoint.fragment().is_none()
                && endpoint.username().is_empty()
                && endpoint.password().is_none(),
            "Enter only the signal-cli host and port"
        );
        let aci = Uuid::parse_str(aci).ok().filter(|aci| !aci.is_nil());
        Ok(Self {
            endpoint,
            aci: aci.context("Enter the Signal account's service ID")?,
        })
    }

    fn url(&self, path: &str) -> Url {
        let mut url = self.endpoint.clone();
        url.set_path(path);
        url
    }
}

impl fmt::Debug for Device {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Device")
            .field("endpoint", &self.endpoint.as_str())
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Readiness {
    Checking,
    /// The account is present and its receive stream is open.
    Ready {
        version: String,
    },
    DaemonUnavailable,
    UnsupportedVersion {
        found: String,
    },
    /// The daemon was started for one account, so Mercury cannot verify which one answers.
    SingleAccountDaemon,
    AccountMissing,
    StreamInterrupted,
}

impl Readiness {
    /// What the operator should do. `None` while there is nothing to repair.
    pub fn action(&self) -> Option<&'static str> {
        Some(match self {
            Self::Checking | Self::Ready { .. } => return None,
            Self::DaemonUnavailable => {
                "Check that the signal-cli HTTP daemon is running at the configured address and answering RPC requests."
            }
            Self::UnsupportedVersion { .. } => {
                "Install signal-cli 0.14.10 or a later 0.14 release, then restart the daemon."
            }
            Self::SingleAccountDaemon => {
                "Restart the signal-cli daemon without an account option so the account can be verified."
            }
            Self::AccountMissing => {
                "Link this device again from Signal on your phone, or select a linked account."
            }
            Self::StreamInterrupted => {
                "Messages are not arriving. Mercury is reconnecting; check the signal-cli daemon if this continues."
            }
        })
    }
}

/// What the receive stream delivers. A parser must drop any partial event at `Opened`.
#[derive(Debug, PartialEq, Eq)]
pub enum Received {
    Opened,
    Bytes(Vec<u8>),
}

#[derive(Clone, Copy)]
struct Timing {
    request: Duration,
    /// The daemon sends a keepalive every 15 seconds unless configured otherwise.
    idle: Duration,
    /// How often an open stream's account is checked again. An unlinked account keeps its stream.
    recheck: Duration,
    retry: (Duration, Duration),
}

const TIMING: Timing = Timing {
    request: Duration::from_secs(10),
    idle: Duration::from_secs(50),
    recheck: Duration::from_secs(60),
    retry: (Duration::from_secs(1), Duration::from_secs(60)),
};

/// One device's receive stream and its current status. Dropping it closes the stream.
pub struct Link {
    state: watch::Receiver<Readiness>,
    repair: Arc<Notify>,
    task: JoinHandle<()>,
}

impl Link {
    /// Start checking `device` and forward its stream to `sink`. Ends when the sink closes.
    pub fn open(device: Device, sink: mpsc::Sender<Received>) -> Result<Self> {
        Self::with_timing(device, sink, TIMING)
    }

    fn with_timing(device: Device, sink: mpsc::Sender<Received>, timing: Timing) -> Result<Self> {
        Ok(Self::spawn(Worker::new(
            device,
            sink,
            timing,
            watch::channel(None).1,
        )?))
    }

    fn spawn(worker: Worker) -> Self {
        Self {
            state: worker.state.subscribe(),
            repair: worker.repair.clone(),
            task: tokio::spawn(worker.run()),
        }
    }

    pub fn state(&self) -> Readiness {
        self.state.borrow().clone()
    }

    /// Wait for the next status change. `None` once the link has ended.
    pub async fn changed(&mut self) -> Option<Readiness> {
        self.state.changed().await.ok()?;
        Some(self.state.borrow_and_update().clone())
    }

    /// Check again now. A transient RPC failure does not replace a working receive stream.
    pub fn repair(&self) {
        self.repair.notify_one();
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Doubling delay with jitter, so several links do not retry a restarted daemon together.
fn jittered(delay: Duration) -> Duration {
    let random = RandomState::new().build_hasher().finish() as u32;
    delay / 2 + (delay / 2).mul_f64(f64::from(random) / f64::from(u32::MAX))
}

struct Worker {
    daemon: Daemon,
    sink: mpsc::Sender<Received>,
    state: watch::Sender<Readiness>,
    repair: Arc<Notify>,
}

impl Worker {
    fn new(
        device: Device,
        sink: mpsc::Sender<Received>,
        timing: Timing,
        committed: watch::Receiver<Option<String>>,
    ) -> Result<Self> {
        Ok(Self {
            daemon: Daemon::new(device, timing, committed)?,
            sink,
            state: watch::channel(Readiness::Checking).0,
            repair: Arc::new(Notify::new()),
        })
    }

    async fn run(self) {
        let (first, longest) = self.daemon.timing.retry;
        let mut delay = first;
        // Read from the daemon, or a new stream's mark, but not yet taken by the sink.
        let mut waiting = VecDeque::new();
        while !self.sink.is_closed() {
            let problem = match self.daemon.connect().await {
                Ok((version, stream)) => {
                    self.publish(Readiness::Ready { version });
                    let opened = Instant::now();
                    let Some(problem) = self.forward(stream, &mut waiting).await else {
                        return;
                    };
                    // A daemon that keeps accepting and dropping the stream still backs off.
                    if opened.elapsed() >= longest {
                        delay = first;
                    }
                    problem
                }
                Err(problem) => problem,
            };
            self.publish(problem);
            tokio::select! {
                () = sleep(jittered(delay)) => delay = (delay * 2).min(longest),
                () = self.repair.notified() => delay = first,
                () = self.deliver(&mut waiting) => return,
            }
        }
    }

    /// Hand over what a closed stream left behind. Ends only when the sink closes.
    async fn deliver(&self, waiting: &mut VecDeque<Received>) {
        while !waiting.is_empty() {
            let Ok(permit) = self.sink.reserve().await else { return };
            if let Some(next) = waiting.pop_front() {
                permit.send(next);
            }
        }
        self.sink.closed().await;
    }

    fn publish(&self, next: Readiness) {
        self.state.send_if_modified(|state| {
            let changed = *state != next;
            *state = next;
            changed
        });
    }

    /// Pass the stream on until it fails. `None` means the sink closed. A full sink stops reading,
    /// never the account checks or a repair.
    async fn forward(
        &self,
        mut stream: Response,
        waiting: &mut VecDeque<Received>,
    ) -> Option<Readiness> {
        let timing = self.daemon.timing;
        // One mark is enough for streams that came and went unread, which also bounds what waits.
        if waiting.back() != Some(&Received::Opened) {
            waiting.push_back(Received::Opened);
        }
        let mut check_at = Instant::now() + timing.recheck;
        // Opened is queued, so the idle arm stays disabled until the first delivery.
        let mut silent_at = Instant::now();
        loop {
            tokio::select! {
                permit = self.sink.reserve(), if !waiting.is_empty() => {
                    permit.ok()?.send(waiting.pop_front()?);
                    // Counted once the sink took it: a slow reader is not a silent daemon.
                    silent_at = Instant::now() + timing.idle;
                    continue;
                }
                chunk = stream.chunk(), if waiting.is_empty() => {
                    let Ok(Some(bytes)) = chunk else { return Some(Readiness::StreamInterrupted) };
                    waiting.push_back(Received::Bytes(bytes.to_vec()));
                    continue;
                }
                () = sleep_until(silent_at), if waiting.is_empty() => {
                    return Some(Readiness::StreamInterrupted);
                }
                () = self.sink.closed() => return None,
                () = sleep_until(check_at) => {}
                () = self.repair.notified() => {}
            }
            check_at = Instant::now() + timing.recheck;
            // RPC health and the receive stream can fail independently.
            match self.daemon.recheck().await {
                Ok(version) => self.publish(Readiness::Ready { version }),
                Err(Readiness::DaemonUnavailable) => self.publish(Readiness::DaemonUnavailable),
                Err(problem) => return Some(problem),
            }
        }
    }
}

struct Daemon {
    device: Device,
    committed: watch::Receiver<Option<String>>,
    client: Client,
    timing: Timing,
}

impl Daemon {
    /// Check the daemon and open the receive stream, in an order that never receives messages for
    /// an account the operator did not select.
    async fn connect(&self) -> Result<(String, Response), Readiness> {
        let version = self.version().await?;
        // A single-account daemon ignores the account below and would stream whichever it has.
        self.lists_account().await?;
        let stream = self.receive().await?;
        // Asking for the stream makes the daemon load an account linked since it started, so the
        // list is only conclusive now.
        if self.lists_account().await? {
            Ok((version, stream))
        } else {
            Err(Readiness::AccountMissing)
        }
    }

    async fn recheck(&self) -> Result<String, Readiness> {
        if !self.lists_account().await? {
            return Err(Readiness::AccountMissing);
        }
        self.version().await
    }

    async fn version(&self) -> Result<String, Readiness> {
        let reply = self.rpc("version", None).await?;
        Self::checked_version(&reply)
    }

    fn checked_version(reply: &Value) -> Result<String, Readiness> {
        let found = reply["result"]["version"].as_str().ok_or(Readiness::DaemonUnavailable)?;
        if supported(found) {
            Ok(found.to_owned())
        } else {
            Err(Readiness::UnsupportedVersion {
                found: printable(found),
            })
        }
    }

    async fn lists_account(&self) -> Result<bool, Readiness> {
        Ok(self.account().await?.is_some())
    }

    async fn account(&self) -> Result<Option<Value>, Readiness> {
        let reply = self.rpc("listAccounts", None).await?;
        if reply["error"]["code"] == -32601 {
            return Err(Readiness::SingleAccountDaemon);
        }
        let accounts = reply["result"].as_array();
        let accounts = accounts.ok_or(Readiness::DaemonUnavailable)?;
        Ok(accounts
            .iter()
            .find(|account| {
                account["aci"]
                    .as_str()
                    .and_then(|aci| Uuid::parse_str(aci).ok())
                    == Some(self.device.aci)
            })
            .cloned())
    }

    fn new(
        device: Device,
        timing: Timing,
        committed: watch::Receiver<Option<String>>,
    ) -> Result<Self> {
        let client = Client::builder()
            .no_proxy()
            .redirect(redirect::Policy::none())
            .connect_timeout(timing.request)
            .build()?;
        Ok(Self {
            device,
            committed,
            client,
            timing,
        })
    }

    async fn rpc(&self, method: &str, account: Option<Uuid>) -> Result<Value, Readiness> {
        let id = Uuid::from_u64_pair(RandomState::new().build_hasher().finish(), 0).to_string();
        let mut request = json!({"jsonrpc":"2.0","id":id,"method":method});
        if let Some(aci) = account {
            request["params"] = json!({"account":aci.to_string()});
        }
        self.exchange(&request)
            .await
            .filter(|reply| valid_rpc_reply(reply, &id))
            .ok_or(Readiness::DaemonUnavailable)
    }

    async fn exchange(&self, body: &Value) -> Option<Value> {
        let request = self.client.post(self.device.url("/api/v1/rpc")).json(body);
        timeout(self.timing.request, async {
            let response = request.send().await.ok()?;
            if response.status() != StatusCode::OK {
                return None;
            }
            read(response).await
        })
        .await
        .ok()
        .flatten()
    }

    async fn receive(&self) -> Result<Response, Readiness> {
        let mut url = self.device.url("/api/v1/events");
        url.query_pairs_mut()
            .append_pair("account", &self.device.aci.to_string());
        let mut request = self
            .client
            .get(url)
            .header(header::ACCEPT, "text/event-stream");
        if let Some(id) = self.committed.borrow().as_deref() {
            request = request.header("Last-Event-ID", id);
        }
        let Ok(Ok(response)) = timeout(self.timing.request, request.send()).await else {
            return Err(Readiness::DaemonUnavailable);
        };
        let events = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|kind| kind.to_str().ok())
            .is_some_and(|kind| kind.starts_with("text/event-stream"));
        match response.status() {
            StatusCode::OK if events => Ok(response),
            StatusCode::BAD_REQUEST => Err(Readiness::AccountMissing),
            _ => Err(Readiness::DaemonUnavailable),
        }
    }
}

// A matching ID cannot turn contradictory success/error evidence into a verified account.
fn valid_rpc_reply(reply: &Value, id: &str) -> bool {
    if reply["jsonrpc"] != "2.0" || reply["id"] != id {
        return false;
    }
    match (reply.get("result"), reply.get("error")) {
        (Some(_), None) => true,
        (None, Some(error)) => error["code"].is_i64() && error["message"].is_string(),
        _ => false,
    }
}

async fn read(mut response: Response) -> Option<Value> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if body.len() + chunk.len() > MAX_REPLY {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).ok()
}

/// The 0.14 series from 0.14.10. A later minor release can change the interface.
fn supported(version: &str) -> bool {
    numbers(version).is_some_and(|[major, minor, patch]| {
        (major, minor) == (0, 14) && patch >= MIN_PATCH
    })
}

/// A plain release number, with parts too short to hold a phone number or an account ID.
fn numbers(version: &str) -> Option<[u64; 3]> {
    let parts: Vec<_> = version.split('.').collect();
    let [major, minor, patch] = parts[..] else {
        return None;
    };
    let number = |part: &str, digits: usize| {
        let plain = part.len() <= digits && part.bytes().all(|byte| byte.is_ascii_digit());
        plain.then(|| part.parse().ok()).flatten()
    };
    Some([number(major, 2)?, number(minor, 2)?, number(patch, 3)?])
}

/// The daemon chooses this text and a status shows it, so repeat only a release number.
fn printable(version: &str) -> String {
    numbers(version).map_or_else(|| "unknown".into(), |_| version.to_owned())
}

#[cfg(test)]
mod tests;
