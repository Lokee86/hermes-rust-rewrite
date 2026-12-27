//! Local owner discovery uses the stock one-request-per-connection protocol.
mod cli;
mod migration;
mod restart;
use restart::Supervisor;
pub use migration::default_dir;
mod holder;
#[cfg(unix)]
#[path = "unix.rs"]
mod transport;
#[cfg(windows)]
#[path = "windows.rs"]
mod transport;
use crate::{SessionGrant, Shared, client::GatewayClient};
use anyhow::{Context, Result, bail, ensure};
pub use cli::operator_error_json;
pub use cli::{dispatch_role, serve};
pub(super) use holder::{address_holder, bind_error};
use mercury_engine::Config;
use serde_json::{Value, json};
use std::{
    fs::{self, File, OpenOptions}, io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    time::Duration,
};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::time::{Instant, sleep, timeout};
use tokio_util::sync::CancellationToken;

/// Optional local runtime adapters must respect the same backend as captured commands.
pub fn uses_local_terminal(profile: &Path) -> bool {
    crate::shell_exec::backend(profile) == "local"
}

const CONTROL_TIMEOUT: Duration = Duration::from_secs(3);
const STARTUP_TIMEOUT: Duration = Duration::from_secs(15);

pub(super) struct ProfileLock(File);

impl Drop for ProfileLock {
    fn drop(&mut self) {
        // A forked child can still hold this open file description while it starts.
        let _ = self.0.unlock();
    }
}

pub(super) fn try_profile_lock(root: &Path) -> Result<Option<ProfileLock>> {
    let acquired = (|| -> Result<Option<ProfileLock>> {
        let _renames = lock_profile_renames(root)?;
        Ok(try_local_owner_lock(root)?.map(ProfileLock))
    })();
    acquired.map_err(|error| {
        let message = mercury_engine::storage_cause::refused(
            "Could not lock this profile's gateway owner",
            &error,
        );
        error.context(message)
    })
}

/// Serialize startup with profile moves. The file is outside the directory
/// being renamed, since Windows rejects a move with the owner file open.
pub(super) fn lock_profile_renames(root: &Path) -> Result<Option<File>> {
    let Some(profiles) = root.parent()
        .filter(|parent| parent.file_name().is_some_and(|name| name == "profiles")) else {
        return Ok(None);
    };
    let file = OpenOptions::new().read(true).write(true).create(true).truncate(false)
        .open(profiles.join(".gateway-profile-renames.lock"))?;
    file.lock()?;
    Ok(Some(file))
}

pub(super) fn try_local_owner_lock(root: &Path) -> Result<Option<File>> {
    let lock = OpenOptions::new().read(true).write(true).create(true).truncate(false)
        .open(root.join("gateway-owner.lock"))?;
    match lock.try_lock() {
        Ok(()) => Ok(Some(lock)),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(err)) => Err(err.into()),
    }
}

/// Advance the profile's owner epoch while its exclusive owner lock is held.
pub(super) fn advance_authority_epoch(root: &Path) -> Result<u64> {
    let path = root.join("gateway-authority-epoch");
    let previous = match File::open(&path) {
        Ok(file) => {
            let mut raw = String::new();
            file.take(64).read_to_string(&mut raw)?;
            ensure!(raw.len() < 64, "Invalid gateway authority epoch state");
            raw.trim().parse::<u64>().context("Invalid gateway authority epoch state")?
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
        Err(error) => return Err(error).context("Could not read gateway authority epoch"),
    };
    let epoch = previous.checked_add(1).filter(|epoch| *epoch <= (1_u64 << 53) - 1)
        .context("Gateway authority epoch exhausted")?;
    let mut file = tempfile::NamedTempFile::new_in(root).map_err(epoch_write_error)?;
    writeln!(file, "{epoch}").map_err(epoch_write_error)?;
    file.as_file().sync_all().map_err(epoch_write_error)?;
    file.persist(&path).map_err(epoch_write_error)?;
    #[cfg(unix)]
    File::open(root)?.sync_all().map_err(epoch_write_error)?;
    Ok(epoch)
}

/// Name the write that did not land and, through the shared classification (#677), its cause.
fn epoch_write_error(error: impl Into<anyhow::Error>) -> anyhow::Error {
    let error = error.into();
    let message = mercury_engine::storage_cause::refused(
        "Could not write the gateway authority epoch",
        &error,
    );
    error.context(message)
}

#[derive(Debug, Clone)]
pub struct OwnerConnection {
    pub origin: String,
    mount: String,
    profile: String,
    control_home: PathBuf,
    instance: String,
    authority_epoch: u64,
    native: bool,
}

/// A one-use native credential for a delegated session actor.
pub struct ScopedSessionTicket {
    api_base_url: String,
    ticket: String,
}

impl ScopedSessionTicket {
    pub fn api_base_url(&self) -> &str {
        &self.api_base_url
    }

    pub fn ticket(&self) -> &str {
        &self.ticket
    }

    pub async fn connect(self, client: &GatewayClient) -> Result<()> {
        client.connect_scoped_grant(&self.api_base_url, &self.ticket).await?;
        Ok(())
    }
}

impl OwnerConnection {
    pub fn is_native(&self) -> bool {
        self.native
    }
    pub fn instance_id(&self) -> &str {
        &self.instance
    }

    /// The profile's API base, including its mount when it shares a listener.
    pub fn api_base_url(&self) -> String {
        format!("{}{}", self.origin, self.mount)
    }

    async fn request(&self, verb: &str, params: Value) -> Result<Value> {
        query(&self.control_home, verb, params)
            .await?
            .context("The gateway has exited")
    }
    fn identity(&self) -> Value {
        json!({"profile_id":self.profile, "instance_id":self.instance})
    }
    async fn ticket(&self, verb: &str, params: Value) -> Result<String> {
        let grant = self.request(verb, params).await?;
        ensure!(
            grant["instance_id"] == self.instance
                && grant["profile_id"] == self.profile
                && grant["runtime_protocol"] == 1
                && grant.get("authority_epoch").is_none_or(|epoch| epoch.as_u64() == Some(self.authority_epoch)),
            "Gateway returned a ticket for a different owner"
        );
        let ticket = grant["ticket"]
            .as_str()
            .filter(|t| !t.is_empty() && t.len() <= 256)
            .context("Missing gateway ticket")?;
        Ok(ticket.to_owned())
    }

    pub async fn connect(&self, client: &GatewayClient) -> Result<()> {
        let mut params = self.identity();
        params["purpose"] = json!("interactive");
        let ticket = self.ticket("session-ticket", params).await?;
        client.connect_local_grant(&self.api_base_url(), &ticket).await?;
        Ok(())
    }

    /// Issue a native ticket carrying only the listed operations and sessions.
    pub async fn mint_scoped(&self, grant: SessionGrant) -> Result<ScopedSessionTicket> {
        ensure!(self.native, "The local owner does not issue scoped session tickets");
        grant.validate()?;
        let mut params = self.identity();
        params["grant"] = serde_json::to_value(grant)?;
        let ticket = self.ticket("rust.scoped-session-ticket", params).await?;
        Ok(ScopedSessionTicket { api_base_url: self.api_base_url(), ticket })
    }

    /// Issue a scoped ticket for one currently native session route.
    pub async fn mint_scoped_at_route(&self, grant: SessionGrant, expected_route_generation: u64) -> Result<ScopedSessionTicket> {
        ensure!(self.native, "The local owner does not issue scoped session tickets");
        grant.validate()?;
        ensure!(grant.sessions.len() == 1 && expected_route_generation > 0, "A native route ticket requires one session and a positive generation");
        let mut params = self.identity();
        params["grant"] = serde_json::to_value(grant)?;
        params["expected_route_generation"] = json!(expected_route_generation);
        let ticket = self.ticket("rust.scoped-session-ticket", params).await?;
        Ok(ScopedSessionTicket { api_base_url: self.api_base_url(), ticket })
    }

    /// Issue a one-use ticket bound to the current generation of a peer route.
    pub async fn mint_peer(&self, session_id: &str, generation: u64) -> Result<ScopedSessionTicket> {
        self.mint_peer_route("rust.peer-session-ticket", session_id, generation).await
    }

    /// Issue a one-use ticket for the unexpired generation of a hosted room.
    pub async fn mint_hosted_room(&self, session_id: &str, generation: u64) -> Result<ScopedSessionTicket> {
        self.mint_peer_route("rust.hosted-room-ticket", session_id, generation).await
    }

    async fn mint_peer_route(&self, verb: &str, session_id: &str, generation: u64) -> Result<ScopedSessionTicket> {
        ensure!(self.native, "The local owner does not issue peer session tickets");
        let mut params = self.identity();
        params["session_id"] = json!(session_id);
        params["generation"] = json!(generation);
        let ticket = self.ticket(verb, params).await?;
        Ok(ScopedSessionTicket { api_base_url: self.api_base_url(), ticket })
    }

    pub async fn connect_scoped(&self, client: &GatewayClient, grant: SessionGrant) -> Result<()> {
        self.mint_scoped(grant).await?.connect(client).await
    }
    pub async fn local_token(&self) -> Result<String> {
        ensure!(
            self.native,
            "This gateway issues interactive session tickets only"
        );
        let reply = self.request("rust.local-token", self.identity()).await?;
        Ok(reply["token"]
            .as_str()
            .context("Missing local token")?
            .to_owned())
    }
    /// Single-use proof for a local HTTP scheduler change. It cannot open
    /// a gateway socket. Send it only to this owner's API base.
    pub async fn job_ticket(&self) -> Result<String> {
        let mut params = self.identity();
        params["purpose"] = json!("job");
        self.ticket("session-ticket", params).await
    }

    pub async fn terminal_ticket(&self) -> Result<(String, String)> {
        let token = self.local_token().await?;
        let api_base = self.api_base_url();
        let response = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(CONTROL_TIMEOUT)
            .build()?
            .post(format!("{api_base}/api/webapp/socket-ticket"))
            .query(&[("socket", "host-terminal")])
            .bearer_auth(token)
            .send()
            .await?
            .error_for_status()?;
        let body: Value = response.json().await?;
        Ok((
            api_base,
            body["ticket"]
                .as_str()
                .filter(|s| !s.is_empty())
                .context("Missing host-terminal ticket")?
                .to_owned(),
        ))
    }
    pub async fn stop(&self) -> Result<()> {
        ensure!(
            self.native,
            "Manage the stock gateway with its own service controls"
        );
        // An owner that is already on its way out can close the connection instead of answering.
        // Whether it is gone decides the outcome.
        let refused = self.request("rust.stop", self.identity()).await.err();
        self.wait_stopped(refused).await
    }

    /// Read the readiness snapshot through the private profile control socket.
    pub async fn readiness(&self) -> Result<Value> {
        ensure!(self.native, "Inspect the stock gateway with its own service controls");
        self.request("rust.readiness", self.identity()).await
    }

    /// Fence admission and return the remaining grace of this owner's drain.
    pub async fn begin_drain(&self, grace: Duration) -> Result<Duration> {
        ensure!(self.native, "Manage the stock gateway with its own service controls");
        crate::drain::validate_grace(grace)?;
        let mut params = self.identity();
        params["grace_ms"] = json!(u64::try_from(grace.as_millis())?);
        let reply = self.request("rust.drain", params).await?;
        let remaining_ms = reply["remaining_ms"].as_u64().context("Missing drain deadline")?;
        let remaining = Duration::from_millis(remaining_ms);
        crate::drain::validate_grace(remaining)?;
        Ok(remaining)
    }

    /// Wait for the draining instance to settle and release its profile lock.
    pub async fn drain(&self, grace: Duration) -> Result<()> {
        ensure!(self.native, "Manage the stock gateway with its own service controls");
        crate::drain::validate_grace(grace)?;
        match self.begin_drain(grace).await {
            // serve() bounds post-drain teardown at 10s and then exits,
            // releasing the flock at process exit; wait past that bound.
            Ok(remaining) => self.wait_for_release(Instant::now() + remaining + Duration::from_secs(12), None).await,
            // An earlier request can finish the drain while a retry connects.
            Err(error) => self.wait_stopped(Some(error)).await,
        }
    }

    async fn wait_stopped(&self, refused: Option<anyhow::Error>) -> Result<()> {
        // serve() bounds teardown at 10s and then exits anyway, releasing
        // the profile flock at process exit; wait past that bound (plus
        // exit margin) to observe the release. An already-gone owner still
        // completes on the first poll in wait_for_release, and a genuine
        // timeout still errors with the refused cause preserved.
        let deadline = Instant::now() + Duration::from_secs(15);
        self.wait_for_release(deadline, refused).await
    }

    async fn wait_for_release(&self, deadline: Instant, refused: Option<anyhow::Error>) -> Result<()> {
        loop {
            // A draining owner can close a control connection without answering it (on Unix
            // the listener's backlog is dropped), which means it is not gone yet.
            match discover_until(Path::new(&self.profile), deadline.min(Instant::now() + CONTROL_TIMEOUT)).await {
                Ok(Some(owner)) if owner.instance != self.instance => return Ok(()),
                Ok(None) if try_profile_lock(Path::new(&self.profile))?.is_some() => return Ok(()),
                Err(e) if Instant::now() >= deadline => return Err(refused.unwrap_or(e).context("Gateway is still shutting down")),
                Ok(_) if Instant::now() >= deadline => return Err(refused.unwrap_or_else(|| anyhow::anyhow!("Gateway is still shutting down"))),
                _ => {}
            }
            sleep(Duration::from_millis(80)).await;
        }
    }
}

pub fn profile_id(root: &Path) -> Result<String> {
    let root = fs::canonicalize(root)?;
    canonical_profile_id(&root)
}

fn canonical_profile_id(root: &Path) -> Result<String> {
    let id = root.to_str().context("Profile path is not valid UTF-8")?;
    #[cfg(windows)]
    {
        if let Some(unc) = id.strip_prefix(r"\\?\UNC\") {
            return Ok(format!(r"\\{unc}"));
        }
        return Ok(id.strip_prefix(r"\\?\").unwrap_or(id).to_owned());
    }
    #[cfg(not(windows))]
    Ok(id.to_owned())
}

async fn query(home: &Path, verb: &str, params: Value) -> Result<Option<Value>> {
    timeout(CONTROL_TIMEOUT, exchange(home, verb, params))
        .await.context("Local gateway control deadline exceeded")?
}

async fn exchange(home: &Path, verb: &str, params: Value) -> Result<Option<Value>> {
    let mut stream = match transport::connect(home).await {
        Ok(stream) => stream,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Ok(None);
        }
        Err(e) => return Err(e).context("Could not connect to the profile control endpoint"),
    };
    send_line(
        &mut stream,
        &json!({"protocol":1,"id":1,"verb":verb,"params":params}),
    )
    .await?;
    let reply = read_line(stream, 512 * 1024).await?;
    ensure!(
        reply["protocol"] == 1 && reply["id"] == 1,
        "Invalid local control response"
    );
    ensure!(
        reply["ok"] == true,
        "Gateway control refused {verb}: {}",
        reply["error"].as_str().unwrap_or("invalid response")
    );
    Ok(Some(reply["result"].clone()))
}

async fn send_line(stream: &mut (impl AsyncWrite + Unpin), v: &Value) -> Result<()> {
    let mut bytes = serde_json::to_vec(v)?;
    bytes.push(b'\n');
    stream.write_all(&bytes).await?;
    stream.flush().await?;
    Ok(())
}
async fn read_line(stream: impl AsyncRead + Unpin, limit: usize) -> Result<Value> {
    let mut buf = Vec::new();
    BufReader::new(stream.take(limit as u64 + 1))
        .read_until(b'\n', &mut buf)
        .await?;
    ensure!(
        buf.last() == Some(&b'\n') && buf.len() <= limit,
        "Invalid control frame length"
    );
    Ok(serde_json::from_slice(&buf)?)
}

fn same_profile(left: &str, right: &str) -> bool {
    #[cfg(windows)]
    {
        left.to_lowercase() == right.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}

async fn resolve(home: &Path, selected: &str, parent: bool) -> Result<Option<OwnerConnection>> {
    let Some(reply) = exchange(home, "resolve-profile", json!({"home":selected})).await? else {
        return Ok(None);
    };
    // A stand-alone owner at the parent home can coexist with a named profile.
    if parent
        && reply["update_fenced"] != true
        && (reply["state"] == "not_served"
            || (reply["state"] == "missing" && reply["control"] == "host"))
    {
        return Ok(None);
    }
    ensure!(
        reply["resolve_protocol"] == 1
            && reply["attachable"] == true
            && reply["update_fenced"] != true,
        "Local owner cannot attach this profile: {}",
        reply["message"].as_str().unwrap_or("not ready")
    );
    let endpoint = &reply["endpoint"];
    let profile = endpoint["profile_id"]
        .as_str()
        .context("Missing owner profile")?;
    ensure!(
        same_profile(profile, selected),
        "Control endpoint returned a different profile"
    );
    ensure!(
        endpoint["runtime_protocol"] == 1
            && endpoint["ws_protocol"] == crate::PROTOCOL
            && endpoint["ticket_protocol_prefix"] == crate::TICKET_PREFIX,
        "Incompatible local gateway"
    );
    let origin = endpoint["api_origin"]
        .as_str()
        .context("Missing local gateway origin")?;
    let origin = crate::client::local_origin(origin)?
        .origin()
        .ascii_serialization();
    let mount = match endpoint.get("api_mount") {
        Some(value) => value.as_str().context("Invalid local profile mount")?,
        None => "",
    };
    ensure!(crate::host::valid_mount(mount), "Invalid local profile mount");
    let instance = endpoint["instance_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .context("Missing owner instance")?
        .to_owned();
    let authority_epoch = endpoint["authority_epoch"].as_u64().filter(|epoch| *epoch > 0)
        .context("Missing owner authority epoch")?;
    Ok(Some(OwnerConnection {
        origin,
        mount: mount.into(),
        profile: profile.into(),
        control_home: home.into(),
        instance,
        authority_epoch,
        native: native_endpoint(endpoint),
    }))
}

fn native_endpoint(endpoint: &Value) -> bool {
    matches!(endpoint["implementation"].as_str(), Some("mercury" | "hermes-rust"))
}

/// Connect a private skill reader to one existing local owner, without
/// starting a profile, changing its provider or accepting a remote URL.
pub async fn connect_skill_client(root: Option<PathBuf>) -> Result<GatewayClient> {
    let root = match root {
        Some(root) => root,
        None => migration::existing_dir()?,
    };
    let root = fs::canonicalize(root).context("Could not open the profile data directory")?;
    let owner = discover(&root)
        .await?
        .context("Start the local profile gateway first")?;
    ensure!(
        owner.is_native(),
        "This command requires the native profile gateway"
    );
    let client = GatewayClient::new(crate::client::ClientOptions::default());
    owner.connect(&client).await?;
    Ok(client)
}

pub async fn discover(root: &Path) -> Result<Option<OwnerConnection>> {
    discover_until(root, Instant::now() + STARTUP_TIMEOUT).await
}

async fn discover_until(root: &Path, deadline: Instant) -> Result<Option<OwnerConnection>> {
    // A starting owner binds before recovery and serves the first lookup once ready.
    // The direct profile and its possible parent share one startup budget.
    tokio::time::timeout_at(deadline, async {
        let id = profile_id(root)?;
        if let Some(owner) = resolve(root, &id, false).await? {
            return Ok(Some(owner));
        }
        if let Some(parent) = root
            .parent()
            .filter(|p| p.file_name().is_some_and(|s| s == "profiles"))
            .and_then(Path::parent)
        {
            return resolve(parent, &id, true).await;
        }
        Ok(None)
    }).await.context("Local gateway discovery deadline exceeded")?
}

pub async fn ensure_local(root: &Path, provider: &Config) -> Result<OwnerConnection> {
    ensure_with(root, provider, &std::env::current_exe()?).await
}

/// Apply an explicitly selected provider to this profile's managed owner.
/// Model selection is per session and never restarts the owner. Credentials
/// are represented only by a digest on the private control endpoint.
pub async fn ensure_configured(root: &Path, provider: &Config) -> Result<OwnerConnection> {
    provider.validate()?;
    for _ in 0..3 {
        let owner = ensure_local(root, provider).await?;
        ensure!(owner.is_native(), "Change provider settings through the existing gateway's own controls");
        let mut params = owner.identity();
        params["configuration"] = json!(provider_identity(provider, owner.instance_id()));
        let reply = owner.request("rust.configure-provider", params).await?;
        if reply["configured"] == true { return Ok(owner); }
        ensure!(reply["stopping"] == true, "The gateway did not acknowledge provider configuration");
        owner.wait_stopped(None).await?;
    }
    bail!("Another client changed the provider; retry your selection")
}

fn provider_identity(provider: &Config, instance: &str) -> String {
    let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
    digest.update(instance.as_bytes());
    digest.update(&[0]);
    digest.update(provider.base_url.trim().trim_end_matches('/').as_bytes());
    digest.update(&[0]);
    digest.update(provider.api_key.trim().as_bytes());
    if !provider.kind.is_auto() {
        digest.update(&[0]);
        digest.update(provider.kind.as_str().as_bytes());
    }
    if provider.kind == mercury_engine::ProviderKind::CliProxyApi
        && let Some(settings) = &provider.cliproxyapi {
        digest.update(&[0]);
        digest.update(&serde_json::to_vec(settings.as_ref()).expect("CLIProxyAPI settings are serializable"));
    }
    digest.finish().as_ref().iter().map(|byte| format!("{byte:02x}")).collect()
}
async fn ensure_with(root: &Path, provider: &Config, exe: &Path) -> Result<OwnerConnection> {
    fs::create_dir_all(root)?;
    if let Some(owner) = discover(root).await? {
        return Ok(owner);
    }
    let mut command = Command::new(exe);
    command
        .args(["gateway","run"])
        .arg("--bound-provider-env")
        .args(["--port", "0", "--ephemeral-token", "--data-dir"])
        .arg(root)
        .env("MERCURY_DATA_DIR", root)
        .env("MERCURY_BASE_URL", &provider.base_url)
        .env("MERCURY_MODEL", &provider.model)
        .env("MERCURY_API_KEY", &provider.api_key)
        .env("MERCURY_PROVIDER_KIND", provider.kind.as_str())
        .env_remove(mercury_engine::environment::legacy(mercury_engine::cliproxyapi::SETTINGS_ENV).unwrap())
        .env_remove(mercury_engine::cliproxyapi::SETTINGS_ENV)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if provider.kind == mercury_engine::ProviderKind::CliProxyApi
        && let Some(settings) = &provider.cliproxyapi {
        provider.validate()?;
        command.env(mercury_engine::cliproxyapi::SETTINGS_ENV, serde_json::to_string(settings.as_ref())?);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .spawn()
        .context("Could not launch the profile gateway")?;
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    loop {
        if let Some(owner) = discover_until(root, deadline).await? {
            // Reap the owner when it later exits, including on Unix.
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            return Ok(owner);
        }
        if let Some(status) = child.try_wait()? {
            ensure!(status.success(), "Gateway startup failed ({status})");
        }
        ensure!(
            Instant::now() < deadline,
            "The profile gateway did not publish its control endpoint"
        );
        sleep(Duration::from_millis(80)).await;
    }
}

pub(super) fn hosted_control(
    home: PathBuf,
    shared: Arc<Shared>,
) -> Result<impl Future<Output = Result<()>> + Send + 'static> {
    let listener = transport::Listener::bind(&home)?;
    let stop = shared.shutdown.clone();
    Ok(async move { serve_control(listener, &home, shared, stop).await })
}

async fn serve_control(
    listener: transport::Listener,
    home: &Path,
    shared: Arc<Shared>,
    stop: CancellationToken,
) -> Result<()> {
    serve_managed(listener, home, shared, stop, Arc::default()).await
}

async fn serve_managed(
    mut listener: transport::Listener,
    home: &Path,
    shared: Arc<Shared>,
    stop: CancellationToken,
    supervisor: Arc<Supervisor>,
) -> Result<()> {
    let profile = Arc::new(profile_id(home)?);
    loop {
        let stream = listener.accept().await?;
        let profile = profile.clone();
        let supervisor = supervisor.clone();
        let shared = shared.clone();
        let stop = stop.clone();
        tokio::spawn(async move {
            let _ = timeout(CONTROL_TIMEOUT, async {
                let mut stream = stream;
                let req = read_line(&mut stream, 64 * 1024).await?;
                // An idle drain can finish immediately. Let its control reply leave
                // the socket before the owner releases the profile.
                let _ack = matches!(req["verb"].as_str(), Some("rust.drain" | "rust.restart")).then(|| shared.admitted_operations.token());
                let (reply, stopping) = control_reply(&req, &profile, &shared, &supervisor).await;
                // A lost reply must still complete an immediate stop.
                let _stop_when_done = stopping.then(|| stop.clone().drop_guard());
                send_line(&mut stream, &reply).await?;
                Result::<()>::Ok(())
            })
            .await;
        });
    }
}

fn profile_ticket(shared: &Shared, params: &Value) -> Result<String> {
    ensure!(
        params
            .as_object()
            .is_some_and(|obj| obj.keys().all(|key| matches!(
                key.as_str(),
                "profile_id" | "instance_id" | "purpose" | "scope" | "restart_wait"
            )))
            && params.get("scope").is_none_or(|scope| scope == "profile")
            && params
                .get("restart_wait")
                .is_none_or(|policy| policy == "refuse"),
        "PermissionError: invalid bootstrap parameters"
    );
    ensure!(!shared.shutdown.is_cancelled(), "owner_draining");
    match params["purpose"].as_str() {
        Some("interactive") => shared.issue_ticket(),
        Some("job") => shared.tickets.issue_job(&shared.profile_id),
        _ => anyhow::bail!("unsupported_purpose"),
    }
    .context("too_many_tickets")
}

fn restart_owner(params: &Value, home: &str, shared: &Arc<Shared>, supervisor: &Supervisor) -> Result<Value> {
    ensure!(params.as_object().is_some_and(|fields| fields.len() == 3), "invalid restart parameters");
    let session = params["session_id"].as_str().context("Missing restart session")?;
    shared.library.session(session).context("Restart session is unavailable in this profile")?;
    let (_, receipt) = shared.drain_with(supervisor.grace, || {
        supervisor.begin(shared.library.root(), home, session)
    })?;
    receipt.context("Gateway is already draining")
}

fn drain_owner(params: &Value, shared: &Arc<Shared>) -> Result<Value> {
    ensure!(params.as_object().is_some_and(|params| params.keys().all(|key| {
        matches!(key.as_str(), "profile_id" | "instance_id" | "grace_ms")
    })), "invalid drain parameters");
    let grace_ms = params["grace_ms"].as_u64().context("Provide a grace period in milliseconds")?;
    let remaining = shared.start_drain(Duration::from_millis(grace_ms))?;
    Ok(json!({"state":"draining","remaining_ms":u64::try_from(remaining.as_millis())?}))
}

async fn control_reply(req: &Value, home: &str, shared: &Arc<Shared>, supervisor: &Supervisor) -> (Value, bool) {
    let id = &req["id"];
    let instance = &shared.instance_id;
    let manager = supervisor.name;
    let params = &req["params"];
    let mut stop = false;
    let result = async {
        ensure!(
            req["protocol"] == 1
                && req.as_object().is_some_and(|o| o
                    .keys()
                    .all(|k| matches!(k.as_str(), "id" | "protocol" | "verb" | "params"))),
            "invalid control envelope"
        );
        let origin = format!("{}://{}", if shared.tls { "https" } else { "http" }, shared.address);
        let profile_mount = &shared.mount;
        let readiness = shared.readiness_snapshot();
        let state = readiness.state;
        let accepting_work = state != crate::readiness::State::Draining;
        let ticket_reply = |ticket: String| {
            json!({"ticket":ticket,"profile_id":home,"instance_id":instance,"authority_epoch":shared.authority_epoch,
                "runtime_protocol":1,"expires_in_seconds":crate::TICKET_TTL.as_secs()})
        };
        match req["verb"].as_str() {
            Some("identify") => Ok(
                json!({"runtime_protocol":1,"state":state,"accepting_work":accepting_work,"instance_id":instance,"authority_epoch":shared.authority_epoch,"api_origin":origin,
                "pid":std::process::id(),"hermes_home":home,"multiplex":!profile_mount.is_empty(),"served_profiles":[{"home":home,"profile_id":home}],
                "supervisor":manager,"capabilities":crate::RUNTIME_CAPABILITIES}),
            ),
            Some("resolve-profile") => {
                ensure!(params.is_object(), "invalid_profile");
                let wanted = params["home"].as_str().context("missing selected home")?;
                let same = same_profile(wanted, home);
                if !same {
                    return Ok(
                        json!({"resolve_protocol":1,"attachable":false,"state":"not_served","message":"this owner serves another profile","endpoint":null}),
                    );
                }
                let message = match state {
                    crate::readiness::State::Ready => "Gateway is ready",
                    crate::readiness::State::Draining => "Gateway is draining existing work",
                    crate::readiness::State::Degraded => "Gateway readiness is degraded; check private status",
                };
                Ok(
                    json!({"resolve_protocol":1,"state":state,"accepting_work":accepting_work,"attachable":true,"update_fenced":false,"control":"self","message":message,
                    "endpoint":{"profile_id":home,"instance_id":instance,"authority_epoch":shared.authority_epoch,"runtime_protocol":1,"api_origin":origin,
                    "api_mount":profile_mount,"multiplex":!profile_mount.is_empty(),"listen_addr":shared.listen.to_string(),"ws_url":format!("{}://{}{profile_mount}/api/ws",if shared.tls { "wss" } else { "ws" },shared.address),"ws_protocol":crate::PROTOCOL,"ticket_protocol_prefix":crate::TICKET_PREFIX,
                    "capabilities":crate::RUNTIME_CAPABILITIES,"implementation":"mercury","supervisor":manager,"control_home":null}}),
                )
            }
            Some(verb @ ("session-ticket" | "rust.scoped-session-ticket" | "rust.peer-session-ticket" | "rust.hosted-room-ticket" | "rust.local-token" | "rust.stop" | "rust.drain" | "rust.restart" | "rust.readiness")) => {
                ensure!(
                    params["profile_id"] == home && params["instance_id"] == instance.as_str(),
                    "owner_identity_mismatch"
                );
                match verb {
                    "session-ticket" => Ok(ticket_reply(profile_ticket(shared, params)?)),
                    "rust.scoped-session-ticket" => {
                        ensure!(
                            params.as_object().is_some_and(|params| params.keys().all(|key| {
                                matches!(key.as_str(), "profile_id" | "instance_id" | "grant" | "expected_route_generation")
                            })),
                            "invalid scoped ticket parameters"
                        );
                        let _operation = shared.admit_operation().map_err(|error| anyhow::Error::msg(error.message))?;
                        let grant: SessionGrant = serde_json::from_value(params["grant"].clone())
                            .context("invalid session grant")?;
                        grant.validate()?;
                        for id in &grant.sessions {
                            shared.library.session(id)
                                .map_err(|_| anyhow::anyhow!("A granted session is unavailable in this profile"))?;
                        }
                        let principal = match params.get("expected_route_generation") {
                            None => crate::permissions::Principal::scoped(shared.profile_id.clone(), grant),
                            Some(value) => {
                                let generation = value.as_u64().filter(|n| *n > 0).context("invalid route generation")?;
                                ensure!(grant.sessions.len() == 1, "A route-scoped ticket requires one session");
                                let id = grant.sessions.iter().next().expect("one session");
                                let session = shared.session(id).await.map_err(|error| anyhow::Error::msg(error.message))?;
                                let view = super::lock(&session.view);
                                ensure!(view.authority.route.is_native() && view.authority.route.generation == generation,
                                    "stale_route: the native route generation changed");
                                crate::permissions::Principal::scoped_at_route(shared.profile_id.clone(), grant, generation)
                            }
                        };
                        let ticket = shared.tickets.issue_scoped(principal)
                            .context("too_many_tickets")?;
                        Ok(ticket_reply(ticket))
                    }
                    "rust.peer-session-ticket" | "rust.hosted-room-ticket" => {
                        ensure!(params.as_object().is_some_and(|params| params.len() == 4 && params.keys().all(|key| {
                            matches!(key.as_str(), "profile_id" | "instance_id" | "session_id" | "generation")
                        })), "invalid peer ticket parameters");
                        let session_id = params["session_id"].as_str()
                            .filter(|id| !id.is_empty() && id.len() <= 256 && !id.chars().any(char::is_control))
                            .context("invalid peer session")?;
                        let generation = params["generation"].as_u64().context("invalid peer generation")?;
                        let _operation = shared.admit_operation().map_err(|error| anyhow::Error::msg(error.message))?;
                        let route = shared.peer_route_grant(session_id, generation, verb == "rust.hosted-room-ticket")
                            .await.map_err(|error| anyhow::anyhow!("{}: {}",
                                error.data["reason"].as_str().unwrap_or("unavailable"), error.message))?;
                        let ticket = shared.tickets.issue_scoped(crate::permissions::Principal::peer(shared.profile_id.clone(), route))
                            .context("too_many_tickets")?;
                        Ok(ticket_reply(ticket))
                    }
                    "rust.local-token" => Ok(json!({"token":shared.token})),
                    "rust.readiness" => Ok(json!({"state":state,"accepting_work":accepting_work,"reasons":readiness.reasons,
                        "supervisor":manager,"pid":std::process::id(),"instance_id":instance,
                        "password_environment_override":crate::auth::password_overridden()})),
                    "rust.restart" => restart_owner(params, home, shared, supervisor),
                    "rust.drain" => drain_owner(params, shared),
                    _ => {
                        shared.fence_admission();
                        stop = true;
                        Ok(json!({"stopping":true}))
                    }
                }
            }
            Some("rust.configure-provider") => {
                ensure!(params["profile_id"] == home && params["instance_id"] == instance.as_str(), "owner_identity_mismatch");
                let configuration = params["configuration"].as_str().context("Missing provider configuration")?;
                ensure!(configuration.len() == 64 && configuration.bytes().all(|byte| byte.is_ascii_hexdigit()), "Invalid provider configuration");
                ensure!(shared.is_accepting_work(), "owner_draining");
                if configuration == provider_identity(&shared.provider(), instance) {
                    return Ok(json!({"configured":true}));
                }
                let sessions = shared.sessions.lock().await;
                let _admissions = super::lock(&shared.admissions);
                ensure!(shared.is_accepting_work(), "owner_draining");
                ensure!(shared.scheduler.gateway_claims()?.is_empty(), "Wait for scheduled gateway work to finish before changing providers");
                ensure!(sessions.values().all(|session| {
                    let view = super::lock(&session.view);
                    !view.running && view.authority.receipts.iter().all(|receipt| receipt.status == "terminal")
                }), "Stop or settle pending gateway work before changing providers");
                for summary in shared.library.authority_sessions()? {
                    if sessions.contains_key(&summary.id) { continue; }
                    let (_, authority) = mercury_engine::read_conversation(&summary.directory)?;
                    ensure!(authority.unwrap_or_default()["receipts"].as_array().into_iter().flatten()
                        .all(|receipt| receipt["status"] == "terminal"),
                        "Stop or settle pending gateway work before changing providers");
                    if let Ok(file) = File::open(summary.directory.join("queued-prompts.json")) {
                        let saved: Value = serde_json::from_reader(file)?;
                        ensure!(saved["entries"].as_array().is_none_or(Vec::is_empty) && saved["in_flight"].is_null(),
                            "Stop or settle pending gateway work before changing providers");
                    }
                }
                // Fence new admissions before acknowledging the restart. The
                // selected endpoint can never be applied to an old queued turn.
                shared.admission_paused.cancel();
                shared.shutdown.cancel();
                stop = true;
                Ok(json!({"stopping":true}))
            }
            _ => bail!("unknown_verb"),
        }
    }.await;
    match result {
        Ok(result) => (
            json!({"ok":true,"id":id,"protocol":1,"result":result}),
            stop,
        ),
        Err(error) => (
            json!({"ok":false,"id":id,"protocol":1,"error":error.to_string()}),
            false,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Gateway, GatewayConfig, client::ClientOptions};

    #[tokio::test]
    async fn discovery_waits_on_one_bound_socket_while_the_owner_starts() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let profile = profile_id(root).unwrap();
        let mut listener = transport::Listener::bind(root).unwrap();
        let responder = async {
            let mut stream = listener.accept().await.unwrap();
            let request = read_line(&mut stream, 4096).await.unwrap();
            assert_eq!(request["verb"], "resolve-profile");
            sleep(CONTROL_TIMEOUT + Duration::from_millis(100)).await;
            send_line(&mut stream, &json!({"protocol":1,"id":request["id"],"ok":true,
                "result":{"resolve_protocol":1,"attachable":true,"endpoint":{
                    "profile_id":profile,"runtime_protocol":1,"ws_protocol":crate::PROTOCOL,
                    "ticket_protocol_prefix":crate::TICKET_PREFIX,"api_origin":"http://127.0.0.1:12345",
                    "instance_id":"starting-owner","authority_epoch":1
                }}
            })).await.unwrap();
        };
        let (owner, _) = tokio::join!(discover(root), responder);
        assert_eq!(owner.unwrap().unwrap().instance_id(), "starting-owner");
    }

    #[tokio::test]
    async fn a_closed_control_endpoint_waits_for_profile_unlock() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let held = try_profile_lock(root).unwrap().unwrap();
        let owner = OwnerConnection {
            origin: String::new(), mount: String::new(), profile: profile_id(root).unwrap(), control_home: root.into(),
            instance: "draining".into(), authority_epoch: 1, native: true,
        };
        let mut stopped = Box::pin(owner.wait_stopped(None));
        assert!(timeout(Duration::from_millis(200), &mut stopped).await.is_err());
        drop(held);
        timeout(Duration::from_secs(2), stopped).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_refused_stop_waits_past_the_old_two_second_budget_for_release() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let held = try_profile_lock(root).unwrap().unwrap();
        let owner = OwnerConnection {
            origin: String::new(), mount: String::new(), profile: profile_id(root).unwrap(), control_home: root.into(),
            instance: "draining".into(), authority_epoch: 1, native: true,
        };
        let mut stopped = Box::pin(owner.wait_stopped(Some(anyhow::anyhow!("refused"))));
        // serve() may take up to its 10s teardown bound before exiting and
        // releasing the flock at process exit; a refused stop must still
        // wait for that release instead of giving up at 2s.
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(2_200)).await;
            drop(held);
        });
        timeout(Duration::from_secs(10), &mut stopped).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn an_invalid_webhook_registry_releases_the_profile_before_retry() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let config = || GatewayConfig::new(root, Config {
            base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(),
            ..Default::default()
        });
        fs::write(root.join("webhooks.json"), "{").unwrap();
        let error = timeout(Duration::from_secs(30), Gateway::start(config())).await.expect("startup did not release its workers").err().unwrap();
        assert!(format!("{error:#}").contains("Invalid webhooks.json"));
        fs::write(root.join("webhooks.json"), "[]").unwrap();
        let gateway = Gateway::start(config()).await.unwrap();
        gateway.shutdown().await.unwrap();
    }

    #[test]
    fn provider_comparison_is_instance_scoped_and_ignores_model_selection() {
        let mut config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "https://api.openai.com/v1/".into(), model: "first".into(), api_key: "synthetic-key".into() };
        let first = provider_identity(&config, "owner-a");
        config.model = "second".into();
        config.base_url.pop();
        assert_eq!(first, provider_identity(&config, "owner-a"));
        assert_ne!(first, provider_identity(&config, "owner-b"));
        config.kind = mercury_engine::ProviderKind::CliProxyApi;
        assert_ne!(first, provider_identity(&config, "owner-a"));
        let prior = provider_identity(&config, "owner-a");
        let mut settings = mercury_engine::cliproxyapi::CliproxyApiOptions::default();
        settings.management_api_key = "management-fixture".into();
        config.cliproxyapi = Some(Arc::new(settings));
        assert_ne!(prior, provider_identity(&config, "owner-a"));
        config.kind = mercury_engine::ProviderKind::Auto;
        config.api_key.push('2');
        assert_ne!(first, provider_identity(&config, "owner-a"));
        assert!(!first.contains("synthetic-key"));
    }

    #[tokio::test]
    async fn provider_restart_refuses_work_then_fences_late_admission() {
        let directory = tempfile::tempdir().unwrap();
        let home = profile_id(directory.path()).unwrap();
        let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "first".into(), api_key: "synthetic-key".into() };
        let gateway = Gateway::start(GatewayConfig::new(directory.path(), config.clone())).await.unwrap();
        let summary = gateway.shared.library.create_session(None, None).unwrap();
        let session = gateway.shared.session(&summary.id).await.unwrap_or_else(|error| panic!("{}", error.message));
        super::super::lock(&session.view).running = true;
        let request = |provider: &Config| json!({"id":1,"protocol":1,"verb":"rust.configure-provider","params":{
            "profile_id":home,"instance_id":gateway.shared.instance_id,
            "configuration":provider_identity(provider, &gateway.shared.instance_id)}});
        let mut model_only = config.clone(); model_only.model = "second".into();
        let (same, stopping) = control_reply(&request(&model_only), &home, &gateway.shared, &Supervisor::default()).await;
        assert_eq!(same["result"]["configured"], true); assert!(!stopping);
        let mut changed = config.clone(); changed.base_url = "http://127.0.0.1:2/v1".into();
        let (busy, stopping) = control_reply(&request(&changed), &home, &gateway.shared, &Supervisor::default()).await;
        assert_eq!(busy["ok"], false); assert!(!stopping); assert!(!gateway.shared.shutdown.is_cancelled());
        super::super::lock(&session.view).running = false;
        let (ready, stopping) = control_reply(&request(&changed), &home, &gateway.shared, &Supervisor::default()).await;
        assert_eq!(ready["result"]["stopping"], true); assert!(stopping);
        let peer = crate::Peer { id: "late-client".into(), events: Arc::default(), stop: CancellationToken::new(), canonical: true, local_native: true, provider_admin: true, verified_identity: None, member: None, principal: None, allow_unattached: false };
        peer.subscribe(&session, &summary.id);
        let late = gateway.shared.submit(&json!({"session_id":summary.id,"text":"late","submission_id":"late"}), &peer).await;
        assert!(late.is_err());
        assert!(super::super::lock(&session.view).authority.receipts.is_empty());
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_waits_for_the_last_profile_lock_holder() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path();
        let config = Config {
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "fixture".into(),
            api_key: String::new(),
            ..Default::default()
        };
        let mut gateway = Gateway::start(GatewayConfig::new(home, config)).await.unwrap();
        let closing_connection = gateway.shared.clone();
        closing_connection.shutdown.cancel();
        gateway.scheduler_task.take().unwrap().await.unwrap();
        gateway.task.take().unwrap().await.unwrap().unwrap();

        let shutdown = gateway.shutdown();
        tokio::pin!(shutdown);
        assert!(
            futures_util::poll!(shutdown.as_mut()).is_pending(),
            "shutdown finished while a closing connection still held the profile lock"
        );
        assert!(try_profile_lock(home).unwrap().is_none());
        drop(closing_connection);

        timeout(Duration::from_secs(5), shutdown).await.unwrap().unwrap();
        assert!(try_profile_lock(home).unwrap().is_some());
    }

    #[cfg(unix)]
    #[test]
    fn dropping_owner_unlocks_a_profile_with_an_inherited_descriptor() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path();
        let owner = try_profile_lock(home).unwrap().unwrap();
        let inherited = owner.0.try_clone().unwrap();
        assert!(try_profile_lock(home).unwrap().is_none());

        drop(owner);

        assert!(try_profile_lock(home).unwrap().is_some());
        drop(inherited);
    }

    #[tokio::test]
    async fn stock_discovery_and_ticket_name_the_same_ready_authority() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().to_owned();
        let profile = profile_id(&home).unwrap();
        let lock = try_profile_lock(&home).unwrap().unwrap();
        let gateway = Gateway::start_profile(
            GatewayConfig::new(&home, Config::from_env()), profile.clone(), "default".into(), lock,
        ).await.unwrap();
        assert!(try_profile_lock(&home).unwrap().is_none());
        let listener = transport::Listener::bind(&home).unwrap();
        let shared = gateway.shared.clone();
        let stop = CancellationToken::new();
        let serve = tokio::spawn({
            let home = home.clone();
            let stop = stop.clone();
            async move {
                tokio::select! {
                    _ = stop.cancelled() => {},
                    result = serve_control(listener, &home, shared, stop.clone()) => result.unwrap(),
                }
            }
        });

        let identifying = query(&home, "identify", json!({})).await.unwrap().unwrap();
        let resolved = query(&home, "resolve-profile", json!({"home":profile})).await.unwrap().unwrap();
        let endpoint = &resolved["endpoint"];
        assert_eq!(identifying["supervisor"], "none");
        assert_eq!(identifying["capabilities"], json!(crate::RUNTIME_CAPABILITIES));
        for key in ["runtime_protocol", "authority_epoch", "instance_id", "api_origin", "supervisor", "capabilities"] {
            assert_eq!(identifying[key], endpoint[key], "{key}");
        }
        assert_eq!(endpoint["profile_id"], profile);
        assert!(endpoint["authority_epoch"].as_u64().is_some_and(|epoch| epoch > 0));

        let owner = discover(&home).await.unwrap().unwrap();
        let mut request = owner.identity();
        request["purpose"] = json!("interactive");
        request["scope"] = json!("profile");
        request["restart_wait"] = json!("refuse");
        let grant = query(&home, "session-ticket", request.clone()).await.unwrap().unwrap();
        for key in ["runtime_protocol", "authority_epoch", "instance_id", "profile_id"] {
            assert_eq!(grant[key], endpoint[key], "{key}");
        }
        request["scope"] = json!("receipt-only");
        assert!(query(&home, "session-ticket", request.clone()).await.is_err());
        request["scope"] = json!("profile");
        request["subject"] = json!("unimplemented-forwarding");
        assert!(query(&home, "session-ticket", request.clone()).await.is_err());
        request.as_object_mut().unwrap().remove("subject");
        request["instance_id"] = json!("stale-owner");
        assert!(query(&home, "session-ticket", request).await.is_err());

        let client = GatewayClient::new(ClientOptions::default());
        owner.connect(&client).await.unwrap();
        let described = client.request("runtime.describe", json!({})).await.unwrap();
        for key in ["authority_epoch", "instance_id", "profile_id", "capabilities"] {
            assert_eq!(described[key], endpoint[key], "{key}");
        }
        let created = client.request("session.create", json!({"source":"tui"})).await.unwrap();
        assert_eq!(created["authority_epoch"], endpoint["authority_epoch"]);
        client.close();
        stop.cancel();
        serve.await.unwrap();
        gateway.shutdown().await.unwrap();
    }

    /// The committed epoch stays readable while a write cannot land, like a volume with no room:
    /// on Unix the folder refuses the temporary file, and on Windows a reader refuses replacement.
    struct BlockedEpoch {
        #[cfg(unix)]
        root: PathBuf,
        #[cfg(windows)]
        reader: File,
    }

    fn block_epoch_write(root: &Path) -> BlockedEpoch {
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let reader = OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(root.join("gateway-authority-epoch"))
                .unwrap();
            BlockedEpoch { reader }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o555)).unwrap();
            BlockedEpoch { root: root.to_owned() }
        }
    }

    impl BlockedEpoch {
        fn release(self) {
            #[cfg(windows)]
            drop(self.reader);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&self.root, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
    }

    #[test]
    fn a_failed_epoch_write_keeps_the_committed_epoch_and_a_retry_advances_once() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        std::fs::write(root.join("gateway-authority-epoch"), "7\n").unwrap();
        let blocked = block_epoch_write(root);
        for _ in 0..2 {
            let error = advance_authority_epoch(root).unwrap_err();
            let message = format!("{error:#}");
            assert!(
                message.contains("Could not write the gateway authority epoch"),
                "{message}"
            );
            assert_eq!(
                std::fs::read_to_string(root.join("gateway-authority-epoch")).unwrap(),
                "7\n",
                "the last committed epoch stays readable while its write fails"
            );
        }
        blocked.release();
        assert_eq!(advance_authority_epoch(root).unwrap(), 8);
        assert_eq!(
            std::fs::read_to_string(root.join("gateway-authority-epoch")).unwrap(),
            "8\n"
        );
    }

    #[test]
    fn a_leftover_owner_lock_is_retaken_and_a_live_owner_is_not_displaced() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        // A previous owner left the file behind; it holds no lock any more.
        std::fs::write(root.join("gateway-owner.lock"), b"").unwrap();
        let held = try_profile_lock(root).unwrap().unwrap();
        assert!(try_profile_lock(root).unwrap().is_none(), "a live owner was displaced");
        drop(held);
        assert!(
            try_local_owner_lock(root).unwrap().is_some(),
            "the leftover lock file must be taken once no owner holds it"
        );
    }

    #[test]
    fn a_profile_lock_that_cannot_be_created_names_the_lock_operation() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        std::fs::create_dir(root.join("gateway-owner.lock")).unwrap();
        let Err(error) = try_profile_lock(root) else {
            panic!("a lock path that is a directory cannot be locked");
        };
        let message = format!("{error:#}");
        assert!(message.contains("Could not lock this profile's gateway owner"), "{message}");
    }

    #[test]
    fn a_rename_lock_that_cannot_be_created_names_the_lock_operation() {
        let directory = tempfile::tempdir().unwrap();
        let profiles = directory.path().join("profiles");
        let root = profiles.join("alpha");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir(profiles.join(".gateway-profile-renames.lock")).unwrap();
        let Err(error) = try_profile_lock(&root) else {
            panic!("a rename lock path that is a directory cannot be locked");
        };
        let message = format!("{error:#}");
        assert!(message.contains("Could not lock this profile's gateway owner"), "{message}");
        assert!(
            message.contains("Check that this profile's folder is writable.")
                || message.contains("Check this profile's storage access."),
            "{message}"
        );
    }
}
