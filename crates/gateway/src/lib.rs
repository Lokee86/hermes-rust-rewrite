//! Authenticated loopback WebSocket gateway for the native Rust engine.
//!
//! This is a documented subset of the upstream legacy and `hermes-gateway-v1` wires,
//! not an implementation of the entire upstream dashboard or session authority.

pub mod client;
pub mod messaging;
pub mod owner;
pub mod replay;
pub mod stock_plugins;
mod memory_capture;
mod memory_move;
mod profile_memory;
mod governed_memory;
mod python_history;
mod python_memory;
mod slash_commands;
mod native_commands;
mod native_command_runner;
mod cpa_status;
mod ego_commands;
mod methods;
mod permissions;
mod peer_routes;
pub use peer_routes::peer_adapter;
pub use permissions::{SessionGrant, SessionOperation};
pub use peer_routes::{HostedRoomLease, PeerIdentity, SessionRoute};
use permissions::{EffectActor, EffectIdentity, Principal, Refusal};
mod provider;
mod provider_catalog;
mod creation;
mod skill_commands;
mod skill_consolidation;
mod skill_curator;
mod skill_reviews;
mod tls;

pub use tls::TlsConfig;

mod auth;
mod http_runs;
#[cfg(test)]
mod report_fixture;
pub mod rest;
mod run_projection;
mod teams;
mod roster_sessions;
mod shell_exec;
mod workspace_recovery;
mod transcript_page;
mod tool_preview;
mod upload;
mod webhooks;
mod terminal;
mod archived_tools;
mod authority;
mod plugin_updates;
mod scheduler;
mod session_export;
mod session_stats;
mod session_listing;
mod session_loop;
mod catalog;
mod drain;
mod host;
mod shutdown_bound;
mod readiness;
mod storage_notice;
mod status_report;
mod summary_preparation;
pub use status_report::capture_report_environment;
mod socket_events;
mod socket_dispatch;
mod reply_hold;
mod text_batch;
mod turn_control;
impl text_batch::TextChunk for Event {
    fn text(&mut self) -> Option<&mut String> {
        match self { Event::Text(text) => Some(text), _ => None }
    }
}
mod client_hello;
mod worker_executions;
use authority::{Authority, Claim, Receipt};
use reply_hold::ReplyHold;
pub use host::GatewayHost;
use shutdown_bound::{
    SHUTDOWN_PHASE_TIMEOUT, ShutdownFuture, await_profile_released, await_shutdown_group,
    await_shutdown_phase, await_shutdown_task,
};
mod telegram_host;
use mercury_engine::{
    Attachment, ConversationWriter,
    memory_capture::{CaptureBinding, PendingMemoryCapture},
    models::{GenerationOptions, NativeRoute},
    stage_timings::{self, StageName},
};
use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    extract::{
        ConnectInfo, Query, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures_util::{Sink, SinkExt, StreamExt};
use mercury_engine::{CancellationToken, Config, Entry, Event, History, Session, Status};
use mercury_library::{Library, SessionSummary};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    fs::{self, File},
    io::Write,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex as StdMutex, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tempfile::NamedTempFile;
use tokio::{
    net::TcpListener,
    sync::{Mutex, RwLock, mpsc, OwnedRwLockReadGuard, OwnedRwLockWriteGuard},
    task::JoinHandle,
};
use uuid::Uuid;

const PROTOCOL: &str = "hermes-gateway-v1";
const RUNTIME_CAPABILITIES: &[&str] = &["session-authority-v1", "rust-engine-subset-v1", "event-replay-v1", "session-recovery-v1"];
const TICKET_PREFIX: &str = "hermes-gateway-ticket.";
const TICKET_TTL: Duration = Duration::from_secs(30);
const MAX_SESSIONS: usize = 64;
const MAX_CONNECTIONS: usize = 32;
const MAX_REPLAY_EVENTS: usize = 512;
const MAX_REPLAY_BYTES: usize = 524_288;
const MAX_PROMPT_BYTES: usize = mercury_engine::MAX_PROMPT_BYTES;

/// Methods implemented by this crate. Other methods return JSON-RPC -32601.
pub const METHODS: &[&str] = &[
    "ping",
    "gateway.ping",
    "rpc.discover",
    "runtime.describe",
    "gateway.capabilities",
    "client.capabilities",
    "client.hello",
    "session.create",
    "session.route",
    "session.handoff",
    "room.handoff",
    "peer.submit",
    "peer.result",
    "peer.cancel",
    "session.resume",
    "session.activate",
    "session.branch",
    "session.branch_whole",
    "session.list",
    "session.active_list",
    "session.history",
    "session.info",
    "session.status",
    "session.export",
    "session.transcript",
    "session.stats",
    "session.events.since",
    "session.events.stats",
    "session.interrupt",
    "session.close",
    "session.detach",
    "session.account_usage",
    "session.title",
    "session.mutate",
    "session.cwd.set",
    "session.rewind.preview",
    "cron.chat",
    "cron.trigger",
    "prompt.submit",
    "prompt.background",
    "prompt.receipt",
    "prompt.cancel",
    "prompt.replace_queued",
    "session.steer",
    "session.redirect",
    "clarify.respond",
    "request.answer",
    "session.control",
    "session.control.read",
    "catalog.session.set",
    "catalog.session.move",
    "catalog.session.move_pin",
    "catalog.session.delete",
    "catalog.bot.delete",
    "catalog.archive_inactive",
    "plugins.memory.sync",
    "plugins.memory.archive_search",
    "commands.catalog",
    "slash.exec",
    "memory.providers",
    "memory.provider.set",
    "provider.get",
    "provider.set",
    "provider.usage",
    "model.save_key",
    "model.disconnect",
    "process.list",
    "process.kill",
    "process.stop",
    "delegation.list",
    "delegation.cancel",
    "prompt.resolve_unknown",
    "prompt.resume_parked",
    "prompt.resume_queue",
    "prompt.steer_queued",
    "file.attach",
    "shell.exec",
    "approval.pending",
    "approval.received",
    "approval.respond",
    "telegram.status",
    "telegram.connect",
    "telegram.disconnect",
    "telegram.send",
    "telegram.resolve_delivery",
    "messaging.status",
    "messaging.resolve_delivery",
    "messaging.restore_route",
    "messaging.bind_conversation",
    "messaging.bind_provisioned_destination",
    "messaging.wake_target",
    "messaging.send",
    "messaging.profile.settings",
    "messaging.profile.enrollment_begin",
    "messaging.profile.enrollment_complete",
    "messaging.profile.enable",
    "messaging.profile.policy",
    "messaging.profile.pair",
    "messaging.profile.pending_pairings",
    "messaging.profile.unpair",
];

// Keep discovery and the default-build inventory on the same compiled registrations.
fn static_methods() -> impl Iterator<Item = &'static str> {
    METHODS.iter()
        .chain(methods::METHODS)
        .chain(teams::METHODS)
        .chain(roster_sessions::METHODS)
        .chain(governed_memory::METHODS)
        .copied()
}

#[cfg(all(test, feature = "reliquary"))]
mod gateway_inventory;

/// Gateway settings. The provider key stays in memory and is never sent to clients.
pub struct GatewayConfig {
    pub bind: SocketAddr,
    pub library_root: PathBuf,
    /// Empty generates a random 256-bit token. Supply a saved token for native clients.
    pub token: String,
    /// Explicit opt-in to serve non-loopback peers. A remote credential is required.
    pub allow_remote: bool,
    /// TLS certificate and key. Required for every non-loopback bind.
    pub tls: Option<TlsConfig>,
    pub provider: Config,
    /// Enables hosted-room execution for callers with native or hosted-peer authority.
    pub hosted_rooms: bool,
    pub adapters: Vec<messaging::AdapterConfig>,
    pub stock_adapters: Vec<messaging::StockAdapter>,
    pub teams_plugin: Option<stock_plugins::TeamsPlugin>,
    pub inbound_adapter: Option<rest::inbound::Adapter>,
    pub worker_plugin: Option<stock_plugins::WorkerPlugin>,
    pub messaging_plugin: Option<stock_plugins::MessagingPlugin>,
    pub prompt_history: Option<stock_plugins::PromptHistoryPlugin>,
    pub document_plugin: Option<stock_plugins::DocumentPlugin>,
    pub image_plugin: Option<mercury_engine::media_tools::ImagePlugin>,
    pub optimization_plugin: Option<OptimizationPlugin>,
    pub plugin_tools: Vec<Arc<dyn mercury_engine::plugin_tools::Tool>>,
    pub mixture_plugin: Option<MixturePlugin>,
    pub peer_adapter: Option<peer_adapter::Loader>,
    pub messaging_audio: Option<Arc<dyn messaging::AudioService>>,
    #[cfg(any(test, feature = "test-support"))]
    telegram_transport: Option<Arc<dyn mercury_telegram::Transport>>,
    #[cfg(test)]
    oauth_fixture: Option<String>,
    #[cfg(test)]
    manual_memory_capture: bool,
}

impl GatewayConfig {
    /// Resolve provider modules for this mount, even when another profile
    /// happens to be the process default.
    pub fn for_profile(home: &Path) -> Self {
        Self::new(home, Config::from_profile_env(Some(home)))
    }

    pub fn new(library_root: impl Into<PathBuf>, provider: Config) -> Self {
        Self {
            bind: ([127, 0, 0, 1], 0).into(),
            library_root: library_root.into(),
            token: String::new(),
            allow_remote: false,
            tls: None,
            provider,
            hosted_rooms: false,
            adapters: Vec::new(),
            stock_adapters: Vec::new(),
            teams_plugin: None,
            inbound_adapter: None,
            worker_plugin: None,
            prompt_history: None,
            messaging_plugin: None,
            document_plugin: None,
            image_plugin: None,
            optimization_plugin: None,
            plugin_tools: Vec::new(),
            mixture_plugin: None,
            peer_adapter: None,
            messaging_audio: None,
            #[cfg(any(test, feature = "test-support"))]
            telegram_transport: None,
            #[cfg(test)]
            oauth_fixture: None,
            #[cfg(test)]
            manual_memory_capture: false,
        }
    }
}

pub struct Gateway;

/// A running listener. Drop cancels its listener and active turns.
pub struct RunningGateway {
    address: SocketAddr,
    tls: bool,
    shared: Arc<Shared>,
    task: Option<JoinHandle<Result<()>>>,
    scheduler_task: Option<JoinHandle<()>>,
    services_task: Option<JoinHandle<()>>,
    profile_released: CancellationToken,
}

impl RunningGateway {
    pub fn address(&self) -> SocketAddr {
        self.address
    }
    pub fn token(&self) -> &str {
        &self.shared.token
    }
    pub fn http_url(&self) -> String {
        format!("{}://{}", if self.tls { "https" } else { "http" }, self.address)
    }
    pub fn websocket_url(&self) -> String {
        format!("{}://{}/api/ws", if self.tls { "wss" } else { "ws" }, self.address)
    }
    pub async fn configure_adapter(&self, config: messaging::AdapterConfig) -> Result<()> {
        self.shared.messaging.configure(&self.shared, config).await
    }
    pub async fn set_adapter_policy(&self, name: &str, policy: messaging::AccessPolicy) -> Result<()> {
        self.shared.messaging.policy(name, policy).await
    }
    pub async fn stop_adapter(&self, name: &str) -> bool {
        self.shared.messaging.stop(name).await
    }
    pub async fn adapter_settings(&self) -> Result<Vec<messaging::ConnectionSettings>> {
        self.shared.messaging.settings().await
    }
    pub async fn begin_adapter_enrollment(&self, name: &str, ttl: Duration) -> Result<messaging::EnrollmentLease> {
        self.shared.messaging.begin_enrollment(name, ttl.as_millis().try_into()?).await
    }
    pub async fn complete_adapter_enrollment(
        &self, name: &str, lease: &str, credential: messaging::EnrollmentCredential,
    ) -> Result<()> {
        self.shared.messaging.complete_enrollment(&self.shared, name, lease, credential).await
    }
    pub async fn enable_adapter(&self, name: &str, enabled: bool) -> Result<()> {
        self.shared.messaging.enable(&self.shared, name, enabled).await
    }
    pub async fn bind_adapter_receiver(&self, receiver: &str, names: &[String]) -> Result<messaging::SharedReceiver> {
        self.shared.messaging.bind_receiver(self.shared.library.root(), receiver, names).await
    }
    pub async fn messaging_status(&self) -> Result<Value> {
        self.shared.messaging.status(&self.shared.profile_id).await
    }
    pub async fn resolve_delivery(
        &self, connection: String, delivery: String, part: u32, attempt: u32,
        resolution: messaging::DeliveryResolution,
    ) -> Result<bool> {
        self.shared.messaging.resolve(connection, delivery, part, attempt, resolution).await
    }
    pub async fn bind_messaging_conversation(&self, destination: &str, binding: &str) -> Result<()> {
        self.shared.messaging.bind_conversation(destination,binding).await
    }
    pub async fn bind_messaging_provisioned_destination(
        &self,
        connection: &str,
        delivery: &str,
        part: u32,
        attempt: u32,
    ) -> Result<String> {
        self.shared.messaging.bind_provisioned_destination(
            self.shared.library.root(), connection, delivery, part, attempt,
        ).await
    }
    pub async fn set_messaging_wake_target(&self, connection: &str, target: messaging::WakeTarget) -> Result<()> {
        self.shared.messaging.set_wake_target(connection,target).await
    }
    pub fn send_messaging_notification(&self, route: &str, request: &str, text: String) -> Result<String> {
        let _operation = self.shared.admit_operation().map_err(|error| anyhow::Error::msg(error.message))?;
        self.shared.messaging.manual_notification(route,request,text)
    }
    /// Publish a committed native reply with its source and audience retained.
    pub fn publish_messaging_result(&self, source: &str, route: &str, request: &str) -> Result<String> {
        let _operation = self.shared.admit_operation().map_err(|error| anyhow::Error::msg(error.message))?;
        self.shared.messaging.attributed_result(source, route, request)
    }
    pub async fn restore_messaging_route(&self, route: String) -> Result<bool> {
        self.shared.messaging.restore_route(route).await
    }
    /// Stop the gateway immediately and wait for its profile lock to be released.
    /// Fails when the profile was not released within the phase bound, so a
    /// caller never reads success while other clones still hold the lock.
    pub async fn shutdown(mut self) -> Result<()> {
        self.shared.stop_now();
        for tool in self.shared.plugin_tools.iter().cloned() {
            tokio::task::spawn_blocking(move || tool.shutdown()).await?;
        }
        if let Some(mut task) = self.scheduler_task.take() {
            if let Err(error) = await_shutdown_task(
                "scheduler",
                "Scheduler task stopped unexpectedly",
                &mut task,
            )
            .await
            {
                eprintln!("gateway shutdown phase scheduler task failed: {error:#}");
            }
        }
        let listener_result = match self.task.take() {
            Some(mut task) => {
                match await_shutdown_task(
                    "listener",
                    "Gateway task stopped unexpectedly",
                    &mut task,
                )
                .await
                {
                    Ok(Some(result)) => result,
                    Ok(None) => Ok(()),
                    Err(error) => Err(error),
                }
            }
            None => Ok(()),
        };
        // On timeout the services task is aborted (see `stop_turns`):
        // futures drop at their await points, so processes a turn
        // itself spawned (shell capture, cron scripts) are killed on
        // drop. Plugin workers and MCP stdio servers are runtime-owned:
        // they survive a turn abort and die at plugins close or
        // process exit. Effects a turn already performed outside the
        // process are not undone.
        let services_result = match self.services_task.take() {
            Some(mut task) => {
                match await_shutdown_task(
                    "services",
                    "Profile services stopped unexpectedly",
                    &mut task,
                )
                .await
                {
                    Ok(_) => Ok(()),
                    Err(error) => Err(error),
                }
            }
            None => Ok(()),
        };
        // Closing HTTP connections can still hold the router state after the listener finishes.
        let profile_released = self.profile_released.clone();
        let shared_weak = Arc::downgrade(&self.shared);
        drop(self);
        let released = await_profile_released(&profile_released, || {
            shared_weak
                .upgrade()
                .map_or(0, |shared| Arc::strong_count(&shared).saturating_sub(1))
        })
        .await;
        let result = listener_result.and(services_result);
        match result {
            Err(error) => Err(error),
            Ok(()) if released => Ok(()),
            Ok(()) => Err(anyhow::anyhow!(
                "gateway profile was not released within {SHUTDOWN_PHASE_TIMEOUT:?}; \
                 other Shared clones still hold the profile lock"
            )),
        }
    }
}

impl Drop for RunningGateway {
    fn drop(&mut self) {
        self.shared.stop_now();
    }
}

impl Gateway {
    pub async fn start(config: GatewayConfig) -> Result<RunningGateway> {
        fs::create_dir_all(&config.library_root)?;
        let lock = owner::try_profile_lock(&config.library_root)?.context("An owner is running for this profile")?;
        let name = mercury_library::profiles::name_for_home(&config.library_root).to_owned();
        Self::start_profile(config, "default".into(), name, lock).await
    }
    async fn start_profile(
        config: GatewayConfig,
        profile_id: String,
        profile_name: String,
        owner_lock: owner::ProfileLock,
    ) -> Result<RunningGateway> {
        ensure!(
            config.bind.ip().is_loopback() || config.allow_remote,
            "The Rust gateway only binds to a loopback address unless remote mode is explicitly enabled"
        );
        ensure!(
            config.bind.ip().is_loopback() || config.tls.is_some(),
            "Remote mode requires TLS: pass --tls-cert and --tls-key"
        );
        let tls_config = match config.tls.as_ref() {
            Some(tls) => Some(tls::config(tls).await?),
            None => None,
        };
        let listener = bind_gateway(config.bind, &config.library_root).await?;
        let bound = listener.local_addr()?;
        let (mut runtime, router) = Self::build_profile(
            config, profile_id, profile_name, owner_lock, bound, String::new(),
        ).await?;
        let stop = runtime.shared.shutdown.clone();
        runtime.task = Some(tokio::spawn(async move {
            let _cancel_profile = stop.clone().drop_guard();
            match tls_config {
                Some(tls) => {
                    let handle: axum_server::Handle<SocketAddr> = axum_server::Handle::new();
                    let shutdown = handle.clone();
                    let stop = stop.clone();
                    tokio::spawn(async move {
                        stop.cancelled().await;
                        shutdown.graceful_shutdown(Some(Duration::from_secs(5)));
                    });
                    match listener.into_std().and_then(|listener| {
                        axum_server::tls_rustls::from_tcp_rustls(listener, tls)
                    }) {
                        Ok(server) => {
                            server
                                .handle(handle)
                                .serve(router.into_make_service_with_connect_info::<SocketAddr>())
                                .await
                        }
                        Err(error) => Err(error),
                    }
                }
                None => {
                    axum::serve(
                        listener,
                        router.into_make_service_with_connect_info::<SocketAddr>(),
                    )
                    .with_graceful_shutdown(stop.cancelled_owned())
                    .await
                }
            }
            .context("Gateway listener failed")
        }));
        Ok(runtime)
    }

    async fn build_profile(
        mut config: GatewayConfig,
        profile_id: String,
        profile_name: String,
        owner_lock: owner::ProfileLock,
        bound: SocketAddr,
        mount: String,
    ) -> Result<(RunningGateway, Router)> {
        ensure!(mount.is_empty() || (!config.allow_remote && config.tls.is_none()),
            "Hosted profiles use the shared loopback listener");
        let tls_enabled = config.tls.is_some();
        if config.token.is_empty() {
            config.token = format!("{}{}", new_id(), new_id());
        }
        ensure!(
            config.token.len() >= 32
                && config.token.len() <= 512
                && config.token.bytes().all(|b| b.is_ascii_graphic()),
            "Gateway token must be 32-512 printable ASCII characters without spaces"
        );
        let mut names = std::collections::HashSet::new();
        for adapter in &config.adapters {
            messaging::Host::validate(adapter)?;
            ensure!(names.insert(adapter.name.clone()), "Duplicate messaging connection name");
        }
        let library = Library::open(&config.library_root)?;
        // The saved active record wins in every mode (see
        // provider::boot_provider): local boots must not resurrect an
        // environment key over a saved or explicitly cleared one. The
        // hosted-mount refusal above (`mount` requires a local profile)
        // is unchanged.
        let (provider_config, provider_route, provider_source) =
            provider::boot_provider(library.root(), config.provider.clone())?;
        let messaging = messaging::Host::open(library.root(), config.messaging_audio, config.stock_adapters)?;
        let scheduler_store = mercury_engine::cron::Store::open_gateway(library.root())?;
        // A wildcard bind serves remote peers, but the local control plane and
        // native clients still address loopback.
        let address = if bound.ip().is_unspecified() {
            let ip = if bound.is_ipv4() {
                IpAddr::V4(Ipv4Addr::LOCALHOST)
            } else {
                IpAddr::V6(Ipv6Addr::LOCALHOST)
            };
            SocketAddr::new(ip, bound.port())
        } else {
            bound
        };
        let mut auth = auth::Auth::load(
            library.root(),
            &config.token,
            address,
            config.allow_remote,
            config.teams_plugin,
            #[cfg(test)]
            config.oauth_fixture.as_deref(),
        )?;
        if !mount.is_empty() {
            auth.use_local_origin();
        }
        ensure!(
            bound.ip().is_loopback() || auth.has_remote_credential(),
            "Remote mode requires MERCURY_DASHBOARD_SESSION_TOKEN or dashboard basic-auth credentials"
        );
        let shutdown = CancellationToken::new();
        let profile_released = CancellationToken::new();
        #[cfg(not(any(test, feature = "test-support")))]
        let telegram = telegram_host::Host::new(library.root(), shutdown.clone());
        #[cfg(any(test, feature = "test-support"))]
        let telegram = match config.telegram_transport.take() {
            Some(transport) => telegram_host::Host::with_transport(library.root(), shutdown.clone(), transport),
            None => telegram_host::Host::new(library.root(), shutdown.clone()),
        };
        let authority_epoch = owner::advance_authority_epoch(library.root())?;
        let provider = Arc::new(StdMutex::new(provider::ProviderState {
            config: provider_config.clone(),
            route: provider_route,
            source: provider_source,
        }));
        let adapter = match config.peer_adapter {
            Some(load) => {
                let scheme = if tls_enabled { "https" } else { "http" };
                load(library.root(), &format!("{scheme}://{address}{mount}"))?
            }
            None => peer_adapter::Adapter::default(),
        };
        let shared = Arc::new(Shared {
            _owner_lock: owner_lock,
            _signal_profile_release: profile_released.clone().drop_guard(),
            authority_epoch,
            hosted_rooms: config.hosted_rooms,
            profile_id,
            memory: profile_memory::NativeSlot::new(library.clone(), &profile_name, provider.clone()),
            plugins: mercury_engine::plugins::PluginRuntime::for_profile(
                library.root().to_owned(), profile_name.clone(), Some(provider_config),
            ),
            other_plugin_profiles: Mutex::new(HashMap::new()),
            python_memory: python_memory::PythonSlot::default(),
            profile_name,
            memory_task: StdMutex::new(None),
            library,
            provider,
            optimization_plugin: config.optimization_plugin,
            plugin_tools: config.plugin_tools,
            mixture_plugin: config.mixture_plugin,
            worker_plugin: config.worker_plugin,
            forward: adapter.forward,
            prompt_history: config.prompt_history,
            routed_submissions: Mutex::new(authority::RoutedSubmissions::default()),
            messaging_plugin: config.messaging_plugin,
            document_plugin: config.document_plugin,
            image_plugin: config.image_plugin,
            token: config.token,
            address,
            listen: bound,
            mount,
            host: std::sync::OnceLock::new(),
            tls: tls_enabled,
            epoch: new_id(),
            instance_id: new_id(),
            shutdown,
            admission_paused: CancellationToken::new(),
            delegation_paused: AtomicBool::new(false),
            drain_deadline: OnceLock::new(),
            admitted_operations: tokio_util::task::TaskTracker::new(),
            readiness: readiness::Readiness::new(),
            sessions: Mutex::new(HashMap::new()),
            bot_lifecycle_locks: Mutex::new(HashMap::new()),
            tickets: auth::Tickets::default(),
            auth,
            terminal: terminal::Host::new(),
            telegram,
            messaging,
            creates: Mutex::new(HashMap::new()),
            catalog_edits: Mutex::new(()),
            dotenv_fingerprints: Mutex::new(HashMap::new()),
            admissions: StdMutex::new(()),
            active_cron_runs: StdMutex::new(std::collections::HashSet::new()),
            turns: StdMutex::new(Vec::new()),
            connections: AtomicUsize::new(0),
            gateway_tasks: tokio_util::task::TaskTracker::new(),
            scheduler: scheduler_store.clone(),
            scheduler_notify: tokio::sync::Notify::new(),
            catalog_changed: tokio::sync::broadcast::channel(8).0,
            skill_curator: skill_curator::SkillCurator::new(),
            webhook_watches: Mutex::new(std::collections::HashSet::new()),
            webhook_coalescer: Mutex::new(webhooks::Coalescer::default()),
            mcp_oauth_flows: Arc::new(mercury_engine::mcp_oauth::Flows::default()),
        });
        let restored: Result<()> = async {
            shared.recover_queued().await?;
            shared.start_python_memory();
            webhooks::recover(&shared).await?;
            shared.telegram.restore(Some(Arc::downgrade(&shared)));
            for adapter in config.adapters {
                shared.messaging.restore(&shared, adapter).await?;
            }
            shared.messaging.restore_stock(&shared).await
        }.await;
        if let Err(error) = restored {
            // Restoration can already have started workers which own the profile lock.
            shared.stop_now();
            shared.stop_services().await;
            let shared_weak = Arc::downgrade(&shared);
            drop(shared);
            let released = await_profile_released(&profile_released, || {
                shared_weak
                    .upgrade()
                    .map_or(0, |shared| Arc::strong_count(&shared).saturating_sub(1))
            })
            .await;
            return if released {
                Err(error)
            } else {
                Err(error.context(
                    "gateway profile was not released during startup-failure cleanup",
                ))
            };
        }
        let scheduler_task = scheduler::start(shared.clone(), scheduler_store);
        shared.skill_curator.note_activity();
        shared.gateway_tasks.spawn(skill_curator::run(shared.clone()));
        plugin_updates::start(shared.clone());
        let capture_memory = stock_plugins::has_memory_plugin();
        #[cfg(test)]
        let capture_memory = capture_memory && !config.manual_memory_capture;
        if capture_memory {
            let owner = shared.clone();
            *lock(&shared.memory_task) = Some(tokio::spawn(owner.run_memory_capture()));
            shared.selected_memory().await;
            shared.memory.wake.notify_one();
        }
        readiness::Readiness::start(&shared).await;
        let router = profile_router(shared.clone(), config.inbound_adapter)
            .merge(adapter.routes.with_state(peer_adapter::PeerOwner(shared.clone())));
        let services = shared.clone();
        let services_task = tokio::spawn(async move {
            services.shutdown.cancelled().await;
            services.stop_services().await;
        });
        Ok((RunningGateway {
            address,
            tls: tls_enabled,
            shared,
            task: None,
            scheduler_task: Some(scheduler_task),
            services_task: Some(services_task),
            profile_released,
        }, router))
    }
}

async fn bind_listener(bind: SocketAddr) -> Result<TcpListener> {
    ensure!(bind.ip().is_loopback(), "The Rust gateway only binds to a loopback address");
    TcpListener::bind(bind).await.map_err(|error| owner::bind_error(bind, error, None))
}

/// Bind a profile's listener. An address conflict also names the Mercury owner
/// that holds it, when the profile store's private identity proves one does.
async fn bind_gateway(bind: SocketAddr, home: &Path) -> Result<TcpListener> {
    match TcpListener::bind(bind).await {
        Ok(listener) => Ok(listener),
        Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
            let holder = owner::address_holder(home, bind).await;
            Err(owner::bind_error(bind, error, holder.as_ref()))
        }
        Err(error) => Err(owner::bind_error(bind, error, None)),
    }
}

async fn serve_listener(listener: TcpListener, router: Router, stop: CancellationToken) -> Result<()> {
    axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(stop.cancelled_owned())
        .await
        .context("Gateway listener failed")
}

fn profile_router(shared: Arc<Shared>, adapter: Option<rest::inbound::Adapter>) -> Router {
    Router::new()
            .route("/health", get(health))
            .route("/", get(auth::landing))
            .route("/api/status", get(auth::status))
            .route("/api/chat/file-upload", post(upload::receive).layer(axum::extract::DefaultBodyLimit::max(upload::MAX_BYTES + 65536)))
            .route("/api/auth/ws-ticket", post(mint_ticket))
            .route("/api/auth/providers", get(auth::providers))
            .route("/api/auth/me", get(auth::me))
            .route("/login", get(auth::login))
            .route("/auth/password-login", post(auth::password_login).layer(axum::extract::DefaultBodyLimit::max(16_384)))
            .route("/auth/native/authorize", get(auth::native_authorize))
            .route("/auth/native/token", post(auth::native_token).layer(axum::extract::DefaultBodyLimit::max(16_384)))
            .route("/auth/native/refresh", post(auth::native_refresh).layer(axum::extract::DefaultBodyLimit::max(16_384)))
            .route("/auth/mercury/start", post(auth::mercury::start).layer(axum::extract::DefaultBodyLimit::max(16_384)))
            .route("/auth/mercury/token", post(auth::mercury::token).layer(axum::extract::DefaultBodyLimit::max(16_384)))
            .route("/auth/mercury/revoke", post(auth::mercury::revoke).layer(axum::extract::DefaultBodyLimit::max(16_384)))
            .route("/auth/mercury/handoff/start", post(auth::mercury::handoff_start).layer(axum::extract::DefaultBodyLimit::max(1024)))
            .route("/auth/mercury/handoff/approve", post(auth::mercury::handoff_approve).layer(axum::extract::DefaultBodyLimit::max(1024)))
            .route("/auth/mercury/handoff/redeem", post(auth::mercury::handoff_redeem).layer(axum::extract::DefaultBodyLimit::max(1024)))
            .route("/auth/logout", post(auth::logout))
            .merge(rest::mobile::routes())
            .route("/api/profiles", get(rest::profiles))
            .route("/api/profiles/active", get(rest::active))
            .route("/api/profiles/sessions", get(rest::profile_sessions))
            .route("/api/profiles/sessions/sidebar", get(rest::sidebar))
            .route("/api/sessions", get(rest::sessions))
            .route("/api/sessions/{session_id}/messages", get(rest::history))
            .route("/api/sessions/{session_id}/messages/{message_id}", get(rest::history))
            .merge(http_runs::routes())
            .merge(rest::inbound::mount(&shared, adapter))
            .route("/api/ws", get(upgrade))
            .route("/api/webapp/socket-ticket", post(terminal::ticket))
            .route("/api/host-terminal", get(terminal::upgrade))
            .route("/webhooks/{name}", post(webhooks::receive))
            .route("/api/messaging/webhooks/{key}", get(messaging::webhook_receiver::challenge).post(messaging::webhook_receiver::receive))
            .layer(axum::middleware::from_fn(restore_authority_host))
            .with_state(shared)
}

/// HTTP/2 carries the requested authority in `:authority`, not a `Host`
/// header. Authentication and origin checks use `Host`, so put it back.
async fn restore_authority_host(
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if !request.headers().contains_key(header::HOST)
        && let Some(authority) = request.uri().authority()
        && let Ok(value) = axum::http::HeaderValue::from_str(authority.as_str())
    {
        request.headers_mut().insert(header::HOST, value);
    }
    next.run(request).await
}

fn new_id() -> String {
    Uuid::new_v4().simple().to_string()
}
/// Token counts under the names the stock gateway uses in `usage`. `prompt` counts every prompt token,
/// and `cache_hit_pct` is left out when nothing was read from the cache.
fn usage_fields(model: &str, usage: &mercury_engine::usage::Usage) -> Value {
    let mut fields = json!({"model":model,"input":usage.input,"output":usage.output,"cache_read":usage.cache_read,
        "cache_write":usage.cache_write,"prompt":usage.prompt(),"completion":usage.output,"total":usage.prompt().saturating_add(usage.output)});
    if let Some(percent) = usage.cache_hit_percent() {
        fields["cache_hit_pct"] = json!(percent);
    }
    fields
}
fn latest_usage(record: mercury_engine::usage::Record) -> Value {
    let mut usage = usage_fields(&record.model, &record.usage);
    if let Some(tier) = record.cache_ttl {
        usage["cache_ttl"] = json!(tier);
    }
    json!({"usage": usage, "latest": true})
}
fn lock<T>(mutex: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}
fn now() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64 / 1000.0
}
fn epoch_time(value: &str) -> f64 {
    chrono::DateTime::parse_from_rfc3339(value)
        .map(|v| v.timestamp_millis() as f64 / 1000.0)
        .unwrap_or(0.0)
}
fn same_secret(left: &str, right: &str) -> bool {
    let mut difference = left.len() ^ right.len();
    for (a, b) in left.bytes().zip(right.bytes()) {
        difference |= (a ^ b) as usize;
    }
    difference == 0
}

struct ListFilter {
    title: Option<String>,
    query: Option<String>,
    workspace: Option<PathBuf>,
    archive: mercury_library::ArchiveFilter,
    include_hidden: bool,
    live_only: bool,
    canonical: bool,
    compact: bool,
    scoped_sessions: Option<std::collections::BTreeSet<String>>,
}

pub use mercury_engine::prompt_cache::OptimizationPlugin;
/// Installed by the optional mixture plugin. Core only owns admission and history.
pub type MixturePlugin = for<'a> fn(&'a Path, &'a str, &'a CancellationToken)
    -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<mercury_engine::Turn>> + Send + 'a>>;

struct Shared {
    forward: Option<peer_adapter::Forward>,
    optimization_plugin: Option<OptimizationPlugin>,
    plugin_tools: Vec<Arc<dyn mercury_engine::plugin_tools::Tool>>,
    mixture_plugin: Option<MixturePlugin>,
    worker_plugin: Option<stock_plugins::WorkerPlugin>,
    prompt_history: Option<stock_plugins::PromptHistoryPlugin>,
    routed_submissions: Mutex<authority::RoutedSubmissions>,
    messaging_plugin: Option<stock_plugins::MessagingPlugin>,
    document_plugin: Option<stock_plugins::DocumentPlugin>,
    image_plugin: Option<mercury_engine::media_tools::ImagePlugin>,
    authority_epoch: u64,
    hosted_rooms: bool,
    profile_id: String,
    profile_name: String,
    memory: Arc<profile_memory::NativeSlot>,
    plugins: Arc<mercury_engine::plugins::PluginRuntime>,
    other_plugin_profiles: Mutex<HashMap<PathBuf, Arc<mercury_engine::plugins::PluginRuntime>>>,
    python_memory: python_memory::PythonSlot,
    memory_task: StdMutex<Option<JoinHandle<()>>>,
    library: Library,
    provider: Arc<StdMutex<provider::ProviderState>>,
    token: String,
    address: SocketAddr,
    /// The address the listener really bound; `address` is the loopback
    /// projection clients dial when that bind is a wildcard.
    listen: SocketAddr,
    mount: String,
    /// The shared listener's other profiles, when this one is mounted on a host.
    host: std::sync::OnceLock<host::Directory>,
    tls: bool,
    epoch: String,
    instance_id: String,
    shutdown: CancellationToken,
    admission_paused: CancellationToken,
    /// Profile-wide delegation spawn pause (`delegation.pause`). Seeded into
    /// each live session's ledger at open and pushed to live ledgers on change.
    delegation_paused: AtomicBool,
    drain_deadline: OnceLock<tokio::time::Instant>,
    admitted_operations: tokio_util::task::TaskTracker,
    readiness: readiness::Readiness,
    sessions: Mutex<HashMap<String, Arc<LiveSession>>>,
    bot_lifecycle_locks: Mutex<HashMap<String, Arc<RwLock<()>>>>,
    tickets: auth::Tickets,
    auth: auth::Auth,
    terminal: terminal::Host,
    telegram: Arc<telegram_host::Host>,
    messaging: messaging::Host,
    creates: Mutex<HashMap<String, catalog::CreationReceipt>>,
    catalog_edits: Mutex<()>,
    dotenv_fingerprints: Mutex<HashMap<String, ring::digest::Digest>>,
    // Serialize admission with drain, provider restart, and idle-only profile operations.
    admissions: StdMutex<()>,
    // Cron runs this process's scheduler tasks are executing right now;
    // recovery scans must never settle these as abandoned.
    active_cron_runs: StdMutex<std::collections::HashSet<String>>,
    turns: StdMutex<Vec<JoinHandle<()>>>,
    connections: AtomicUsize,
    gateway_tasks: tokio_util::task::TaskTracker,
    scheduler: mercury_engine::cron::Store,
    scheduler_notify: tokio::sync::Notify,
    /// Every connected client re-reads the model list when this profile's provider record is
    /// replaced, so an open picker does not keep showing the previous owner's models.
    catalog_changed: tokio::sync::broadcast::Sender<()>,
    skill_curator: skill_curator::SkillCurator,
    webhook_watches: Mutex<std::collections::HashSet<(String, String)>>,
    webhook_coalescer: Mutex<webhooks::Coalescer>,
    mcp_oauth_flows: Arc<mercury_engine::mcp_oauth::Flows>,
    // Drop the scheduler and other owned resources before the profile becomes available.
    _owner_lock: owner::ProfileLock,
    // Fields drop in declaration order. Notify shutdown only after releasing the lock.
    _signal_profile_release: tokio_util::sync::DropGuard,
}

struct OutgoingFrame {
    value: Value,
    revision: Option<reliquary_governance::PolicyRevision>,
}

impl From<Value> for OutgoingFrame {
    fn from(value: Value) -> Self {
        Self { value, revision: None }
    }
}

#[derive(Clone)]
struct Peer {
    id: String,
    events: Arc<socket_events::SocketEvents>,
    stop: CancellationToken,
    canonical: bool,
    // A private local control-socket grant establishes native caller provenance.
    pub(crate) local_native: bool,
    principal: Option<Principal>,
    allow_unattached: bool,
    verified_identity: Option<auth::mercury::VerifiedLogin>,
    member: Option<teams::PolicyActor>,
    // The credential that opened this socket may change gateway settings.
    provider_admin: bool,
}

use socket_events::client_mcp::ClientTurn;

fn client_mcp_enabled(peer: &Peer) -> bool {
    peer.canonical && peer.local_native && peer.member.is_none() && !peer.scoped()
}

fn client_scope(
    peer: Option<&Peer>,
    params: &Value,
    submission: Option<&str>,
) -> Result<Option<ClientTurn>, RpcError> {
    let Some(config) = params.get("client_mcp") else {
        return Ok(None);
    };
    let peer = peer
        .filter(|p| client_mcp_enabled(p))
        .ok_or_else(|| RpcError::invalid("Client tools need a private local owner"))?;
    let session = required_string(params, "session_id")?;
    let submission =
        submission.ok_or_else(|| RpcError::invalid("Client tools need a submission_id"))?;
    if params["queued"] == true {
        return Err(RpcError::invalid("Client tools cannot be queued"));
    }
    socket_events::client_mcp::bind(&peer.events, &peer.stop, session, submission, config)
        .map(Some).map_err(RpcError::invalid)
}

impl Peer {
    fn stock_profile_reader(&self) -> bool {
        self.legacy_owner(permissions::SocketAuth::Ticket)
    }

    fn legacy_owner(&self, auth: permissions::SocketAuth) -> bool {
        !self.canonical && self.provider_admin && !self.scoped() && self.member.is_none()
            && self.principal.as_ref().is_some_and(|p| p.socket_auth == Some(auth))
    }

    fn grant(&self) -> Option<&SessionGrant> {
        self.principal.as_ref().and_then(|principal| principal.grant.as_deref())
    }

    fn peer_route(&self) -> Option<&crate::peer_routes::PeerRouteGrant> {
        self.principal.as_ref().and_then(|principal| principal.peer_route.as_deref())
    }

    fn native_route_generation(&self) -> Option<u64> {
        self.principal.as_ref().and_then(|principal| principal.native_route_generation)
    }

    fn check_native_route(&self, view: &View) -> Result<(), RpcError> {
        if let Some(generation) = self.native_route_generation()
            && (view.authority.route.peer.is_some() || view.authority.route.generation != generation)
        {
            return Err(RpcError::new(4001, "stale_route", "The scoped native route has changed"));
        }
        Ok(())
    }

    fn scoped(&self) -> bool {
        self.grant().is_some()
    }

    /// The actor this connection speaks for. A peer route is never an operator,
    /// and a member keeps its own account instead of borrowing the profile's.
    fn effect_actor(&self) -> EffectActor {
        if let Some(route) = self.peer_route() {
            return EffectActor::Peer { actor: route.identity.actor.clone() };
        }
        if let Some(grant) = self.grant() {
            return EffectActor::Scoped { actor: grant.actor.clone() };
        }
        let account = self.verified_identity.as_ref().map(|login| EffectActor::account(login.identity()));
        if self.member.is_some() {
            return EffectActor::Member { account: account.unwrap_or_default() };
        }
        EffectActor::operator(account)
    }

    fn subscribe(&self, session: &LiveSession, sid: &str) {
        let mut peers = lock(&session.peers);
        self.events.ensure_attached(sid);
        peers.insert(self.id.clone(), self.clone());
        for tool in &session.plugin_tools {
            tool.viewer_opened(&session.profile_root, sid);
        }
    }

    fn unsubscribe(&self, session: &LiveSession, sid: &str) {
        self.detach_viewer(session, sid, false);
    }

    fn detach_viewer(&self, session: &LiveSession, sid: &str, close: bool) -> Vec<Box<dyn FnOnce() + Send>> {
        let mut peers = lock(&session.peers);
        if peers.remove(&self.id).is_none() { return Vec::new(); }
        self.events.remove(sid);
        if !peers.is_empty() { return Vec::new(); }
        session.plugin_tools.iter().filter_map(|tool| tool.viewer_detached(&session.profile_root, sid, close)).collect()
    }
}

async fn finish_session_close(cleanup: Vec<Box<dyn FnOnce() + Send>>) {
    for release in cleanup {
        let _ = tokio::task::spawn_blocking(release).await;
    }
}

// Keep the sequence position so replay cursors and the live stream agree, but
// never send the identity review payload to a session-scoped principal.
fn project_event(event: &Value, scoped: bool) -> Value {
    let payload = &event["payload"];
    if scoped && event["type"] == "approval.request"
        && (payload.get("identity_draft").is_some() || payload["tool_name"] == "ego_identity")
    {
        let mut projected = event.clone();
        projected["type"] = json!("event.redacted");
        projected["payload"] = Value::Null;
        projected
    } else {
        event.clone()
    }
}

const TELEGRAM_SOURCE: &str = "telegram";
const TELEGRAM_ROUTE_PREFIX: &str = "telegram-route:";

#[derive(Clone, Default, Serialize, Deserialize)]
struct Settings {
    #[serde(default)]
    source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    channel_route: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model_endpoint: Option<provider_catalog::ModelEndpoint>,
    #[serde(default)]
    cwd: Option<PathBuf>,
    /// A deliberate `session.cwd.set` choice. On reopen it wins over the
    /// project workspace, matching upstream's pinned session cwd.
    #[serde(default)]
    cwd_explicit: bool,
    /// The client column width last recorded by `terminal.resize`.
    /// Absent until a client names one. Recorded only: no server-side
    /// renderer reads this value at this revision (host-terminal attach
    /// uses its own per-request cols).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cols: Option<u16>,
    #[serde(default)]
    creation_key: Option<String>,
    #[serde(default)]
    creation_fingerprint: Option<String>,
    /// The model the creation request resolved to. Separate from `model`,
    /// which `session.mutate` may change, so a retry is still judged against
    /// the committed creation. Absent on receipts written before it existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    creation_model: Option<String>,
    #[serde(default)]
    metadata_revision: u64,
    #[serde(default)]
    execution_generation: u64,
    #[serde(default)]
    generation_options: GenerationOptions,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    memory_binding: Option<CaptureBinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    governed_memory: Option<governed_memory::ProtectedRoute>,
    #[serde(default)]
    shell_policy: Option<shell_exec::Policy>,
}

impl Settings {
    fn accepts_profile_memory(&self) -> bool {
        !matches!(self.source.as_str(), "subagent" | "recovered" | "import")
    }

    fn is_telegram_session(&self) -> bool {
        self.source == TELEGRAM_SOURCE && self.creation_fingerprint.is_none()
            && self.creation_key.as_deref().is_some_and(|key| key.starts_with(TELEGRAM_ROUTE_PREFIX))
    }

    fn read(dir: &Path) -> Result<Self> {
        ensure!(!memory_move::pending(dir)?, "Conversation move pending. Retry moving it to the same project.");
        Self::read_for_move(dir)
    }
    fn read_for_open(dir: &Path, id: &str) -> Result<Self> {
        let mut settings = Self::read(dir)?;
        settings.relocate_workspace(dir, id);
        Ok(settings)
    }
    fn relocate_workspace(&mut self, dir: &Path, id: &str) -> Option<PathBuf> {
        // A chat's own workspace moves with its profile folder (a profile rename moves the whole
        // folder), so a saved absolute path to it is rebased onto where the chat is now.
        let cwd = self.cwd.as_ref().or_else(|| self.shell_policy.as_ref().map(|policy| &policy.cwd))?;
        if self.source == "scheduled" || !cwd.is_absolute() || cwd.exists()
            || !cwd.ends_with(Path::new("sessions").join(id).join("workspace"))
        {
            return None;
        }
        let destination = dir.join("workspace");
        // A pinned path needs evidence that the chat directory itself moved.
        if self.cwd_explicit && (!destination.is_dir() || cwd.parent().is_some_and(Path::exists)) {
            return None;
        }
        if cwd == &destination {
            return None;
        }
        // The shell policy is evidence for old receipts only. Preserve a default
        // cwd so the engine creates the chat directory on first open.
        let previous = cwd.clone();
        if self.cwd.is_some() {
            self.cwd = Some(destination);
        }
        Some(previous)
    }

    /// Use the same precedence before and after acquiring the session writer.
    /// An explicit selection may be an additional folder of the project.
    fn opening_workspace(&self, library: &Library, id: &str) -> Result<Option<PathBuf>> {
        let Some(cwd) = self.cwd.as_ref().filter(|_| self.source == "scheduled" || self.cwd_explicit) else {
            return Ok(library.workspace_for_session(id)?.or_else(|| self.cwd.clone()));
        };
        // Scheduled recovery must fail on a missing workdir. An interactive
        // chat can resume at the nearest existing ancestor of its saved cwd.
        if self.source == "scheduled" {
            return Ok(Some(cwd.clone()));
        }
        Ok(Some(cwd.ancestors().find(|path| path.is_dir()).unwrap_or(cwd).to_owned()))
    }

    fn verify_import_workspace(
        &self,
        library: &Library,
        summary: &SessionSummary,
        opened: Option<&Path>,
    ) -> std::result::Result<(), RpcError> {
        let latest = Self::read_for_open(&summary.directory, &summary.id).map_err(RpcError::internal)?;
        let project = library.session(&summary.id).map_err(RpcError::internal)?.project_id;
        let workspace = latest.opening_workspace(library, &summary.id).map_err(RpcError::internal)?;
        if project != summary.project_id || latest.cwd_explicit != self.cwd_explicit
            || latest.cwd != self.cwd || latest.source != self.source || workspace.as_deref() != opened
        {
            return Err(RpcError::new(4001, "session_busy", "The imported chat's workspace changed while opening. Open it again."));
        }
        Ok(())
    }

    fn read_for_move(dir: &Path) -> Result<Self> {
        match File::open(dir.join("gateway.json")) {
            Ok(file) => serde_json::from_reader(file).context("Invalid gateway session settings"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }
    fn save(&self, dir: &Path) -> Result<()> {
        let mut file = NamedTempFile::new_in(dir)?;
        serde_json::to_writer_pretty(&mut file, self)?;
        file.write_all(b"\n")?;
        file.as_file().sync_all()?;
        mercury_engine::persist_with_retry(file, &dir.join("gateway.json"))
            .context("Could not save gateway settings")?;
        Ok(())
    }
}

/// A credential rotation recorded while a session's turn was running.
/// The session config keeps the running turn's credential until the turn
/// ends; `Shared::apply_pending_rotation` (worker loop, turn end) and the
/// admission path then apply it so the next admission uses the new key.
/// Receipts admitted before the rotation keep their admitted scope.
#[derive(Clone)]
struct PendingKeyRotation {
    /// Saved endpoint id rotated, or `None` for the gateway-wide provider.
    endpoint_id: Option<String>,
    api_key: String,
    /// Credential config the rotation was saved with (base, kind, key).
    config: Config,
}

struct LiveSession {
    plugin_tools: Vec<Arc<dyn mercury_engine::plugin_tools::Tool>>,
    summary: StdMutex<SessionSummary>,
    dir: PathBuf,
    profile_root: PathBuf,
    settings: StdMutex<Settings>,
    config: StdMutex<Config>,
    pending_rotation: StdMutex<Option<PendingKeyRotation>>,
    engine: Arc<Mutex<Session>>,
    processes: mercury_engine::ProcessControls,
    delegations: mercury_engine::subagents::DelegationControls,
    member_engines: Mutex<HashMap<String, Session>>,
    member_controls: StdMutex<HashMap<String, mercury_engine::ProcessControls>>,
    writer: Arc<ConversationWriter>,
    view: StdMutex<View>,
    peers: StdMutex<HashMap<String, Peer>>,
}

fn operator_conversation(summary: &SessionSummary, settings: &Settings) -> bool {
    matches!(summary.source, mercury_library::SessionSource::Native)
        && !summary.archived
        && summary.bot.is_none()
        && settings.channel_route.is_none()
        && matches!(settings.source.as_str(), "" | "rust" | "native" | "cli" | "tui" | "gui" | "acp" | "tool" | "oneshot")
}

fn require_recovery_owner(peer: &Peer) -> Result<(), RpcError> {
    if peer.canonical && peer.local_native {
        Ok(())
    } else {
        Err(RpcError::new(4403, "permission_denied", "Session recovery needs the private native profile client"))
    }
}

fn can_read_delegations(peer: &Peer) -> bool {
    peer.canonical && !peer.scoped() && peer.member.is_none()
}

fn delegation_snapshot(session: &LiveSession, peer: &Peer, snapshot: &mut Value) {
    if can_read_delegations(peer) {
        let rows = session.delegations.list(None);
        snapshot["delegations"] = if peer.local_native {
            json!(rows)
        } else {
            json!(rows.iter().map(mercury_engine::subagents::outcome).collect::<Vec<_>>())
        };
    }
}

impl LiveSession {
    // Read the saved fallback before taking session locks.
    fn configured_approval_mode(&self) -> String {
        mercury_engine::settings::ProfileSettings::load(&self.profile_root)
            .map(|settings| settings.approval_mode)
            .unwrap_or_else(|_| "unknown".into())
    }
}

fn with_approval_mode(mut info: Value, view: &View, configured: &str) -> Value {
    let mode = if view.running {
        view.turn_approval_mode.as_deref().unwrap_or("unknown")
    } else {
        configured
    };
    info["approval_mode"] = json!(mode);
    info
}

// This hint is specific to the requesting socket. Never put it in a shared
// replay event. A bot's effective policy may come from a different profile.
fn approval_hint(info: &mut Value, peer: &Peer, summary: &SessionSummary, settings: &Settings) {
    info["approval_mode_editable"] = json!(peer.canonical && peer.local_native
        && peer.member.is_none() && !peer.scoped() && peer.peer_route().is_none()
        && summary.roster_audience.is_none() && operator_conversation(summary, settings));
}

struct View {
    /// Identifies this in-memory event buffer, rather than the gateway process.
    /// Reopening an evicted conversation starts a new sequence space.
    replay_epoch: String,
    run_updates: Option<tokio::sync::watch::Sender<()>>,
    history: History,
    running: bool,
    generation: u64,
    revision: u64,
    started: Option<f64>,
    cancel: Option<CancellationToken>,
    current_admission: Option<String>,
    /// Last sequence belonging to the session before this admission started.
    admission_cursor: u64,
    // Current idle queue blocker, scoped to this live view and never persisted.
    queued_claim_failure: Option<Value>,
    turn_approval_mode: Option<String>,
    corrections: Option<(async_channel::Sender<mercury_engine::TurnCorrection>, async_channel::Receiver<mercury_engine::TurnCorrection>)>,
    correction_receipts: VecDeque<(String, ring::digest::Digest)>,
    clarifications: BTreeMap<String, Clarification>,
    approvals: BTreeMap<String, Approval>,
    authority: Authority,
    sequence: u64,
    replay: VecDeque<Value>,
    replay_bytes: usize,
    evicted_through: u64,
    mutations: VecDeque<(String, String, Value)>,
}

struct GroupRoundOutcome<'a> {
    status: &'a str,
    error: Option<&'a str>,
}

impl<'a> GroupRoundOutcome<'a> {
    fn settled(&self) -> bool {
        !matches!(self.status, "pending" | "parked" | "unknown")
    }

    fn value(&self, round: &str) -> Value {
        json!({"group_round_id":round,"status":self.status,"error":self.error})
    }
}

struct OpenGroupRound<'a>(&'a str);

impl View {
    /// Removed bots stay readable without consulting the current roster.
    fn round_members(&self, round: &str) -> Vec<Value> {
        self.authority.round_receipts(round).map(|receipt| {
            let mut row = json!({
                "admission_id":receipt.id,
                "status":receipt.group_round_outcome(self.running).status,
            });
            receipt.group.as_ref().expect("round member").attribute(&mut row);
            row
        }).collect()
    }

    fn open_group_round<'a>(&self, round: Option<&'a str>) -> Option<OpenGroupRound<'a>> {
        round.filter(|round| {
            self.authority.group_round(round, self.running)
                .is_some_and(|outcome| matches!(outcome.status, "pending" | "parked"))
        }).map(OpenGroupRound)
    }

    fn queued_claim_failure(&self) -> Option<&Value> {
        self.failed_queue_head()?;
        self.queued_claim_failure.as_ref()
    }

    fn failed_queue_head(&self) -> Option<&Receipt> {
        let failure = self.queued_claim_failure.as_ref()?;
        let head = self.authority.next_receipt()?;
        (!self.running && self.authority.route.is_native() && self.authority.route.matches_receipt(head)
            && head.status == "queued" && failure["admission_id"] == head.id.as_str()).then_some(head)
    }

    fn clear_claim_failure_for(&mut self, admission: &str) {
        if self.queued_claim_failure.as_ref().is_some_and(|failure| failure["admission_id"] == admission) {
            self.queued_claim_failure = None;
        }
    }
}

struct Clarification {
    identity: EffectIdentity,
    payload: Value,
    expires_ms: i64,
    answer: async_channel::Sender<String>,
}
struct Approval {
    payload: Value,
    action: ApprovalAction,
    tool: Option<String>,
    expires_ms: i64,
    timeout: CancellationToken,
    /// Who asked for the tool, on which profile, session, workspace and turn.
    /// A settle must speak for that identity before the tool may run.
    identity: Option<EffectIdentity>,
}

enum ApprovalAction {
    Tool(async_channel::Sender<bool>),
    Identity { peer: String, apply: Box<dyn FnOnce() -> Result<()> + Send> },
}

enum EventScope {
    ActiveAdmission,
    Session,
}

fn live_tool_approvals(approvals: &BTreeMap<String, Approval>) -> impl Iterator<Item = (&String, &Approval)> {
    approvals.iter().filter(|(_, approval)| approval.tool_is_live())
}

impl Approval {
    fn tool_is_live(&self) -> bool {
        matches!(&self.action, ApprovalAction::Tool(answer) if !answer.is_closed())
            && self.expires_ms > chrono::Utc::now().timestamp_millis()
    }

    fn decline(&self) {
        if let ApprovalAction::Tool(answer) = &self.action {
            let _ = answer.try_send(false);
        }
    }
}

#[derive(Debug)]
struct RpcError {
    code: i64,
    message: String,
    data: Value,
}
type RpcResult = std::result::Result<Value, RpcError>;
impl RpcError {
    fn new(code: i64, reason: &str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: json!({"reason":reason}),
        }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(-32602, "invalid_params", message)
    }
    fn unsupported(message: impl Into<String>) -> Self {
        Self::new(4001, "unsupported_control", message)
    }
    fn branch(error: anyhow::Error) -> Self {
        if error.is::<mercury_library::BranchBusy>() {
            Self::new(4001, "session_busy", error.to_string())
        } else {
            Self::internal(error)
        }
    }
    fn internal(error: impl std::fmt::Display) -> Self {
        Self::new(-32603, "internal_error", error.to_string())
    }
    /// A reused request identity whose request changed. The fields are names
    /// only: a value may be a credential or a private path, and this text is
    /// both logged and framed to the client.
    fn conflict(fields: &[String]) -> Self {
        Self {
            code: 4001,
            message: format!(
                "Creation request identity was reused with different options; changed: {}",
                fields.join(", ")
            ),
            data: json!({"reason":"request_conflict","fields":fields}),
        }
    }
    fn fenced(reason: &str, message: &str, view: &View) -> Self {
        Self {
            code: 4001,
            message: message.into(),
            data: json!({"reason":reason,"revision":view.revision,"execution_generation":view.generation}),
        }
    }
    fn value(self) -> Value {
        json!({"code":self.code,"message":self.message,"data":self.data})
    }
}

impl Shared {
    async fn bot_lifecycle_lock(&self, name: &str) -> Arc<RwLock<()>> {
        self.bot_lifecycle_locks.lock().await
            .entry(name.to_owned())
            .or_insert_with(|| Arc::new(RwLock::new(())))
            .clone()
    }

    async fn bot_read_guard(&self, name: &str) -> OwnedRwLockReadGuard<()> {
        self.bot_lifecycle_lock(name).await.read_owned().await
    }

    async fn try_bot_read_guard(&self, name: &str) -> Option<OwnedRwLockReadGuard<()>> {
        self.bot_lifecycle_lock(name).await.try_read_owned().ok()
    }

    async fn bot_read_guards(&self, names: &[String]) -> Vec<OwnedRwLockReadGuard<()>> {
        let mut names = names.to_vec();
        names.sort();
        names.dedup();
        let mut guards = Vec::with_capacity(names.len());
        for name in names {
            guards.push(self.bot_read_guard(&name).await);
        }
        guards
    }

    async fn bot_write_guard(&self, name: &str) -> OwnedRwLockWriteGuard<()> {
        self.bot_lifecycle_lock(name).await.write_owned().await
    }

    async fn stop_services(&self) {
        self.shutdown.cancel();
        self.stop_turns().await;
        let _ = await_shutdown_phase("webhook_coalescer", async {
            self.webhook_coalescer.lock().await.abort_all();
        })
        .await;
        let _ = await_shutdown_phase("telegram", self.telegram.shutdown()).await;
        let _ = await_shutdown_phase("messaging", self.messaging.shutdown()).await;
        self.stop_turns().await;
        self.gateway_tasks.close();
        let _ = await_shutdown_phase("gateway_tasks", self.gateway_tasks.wait()).await;
        self.admitted_operations.close();
        let _ = await_shutdown_phase("admitted_operations", self.admitted_operations.wait()).await;
    }

    async fn stop_turns(&self) {
        use futures_util::stream::{FuturesUnordered, StreamExt};
        use tokio_util::task::AbortOnDropHandle;

        // Own every worker before waiting for sessions. Memory workers also
        // hold Shared, so detaching either one would keep the profile locked.
        // Share one deadline and leave two seconds for service cleanup.
        let worker_budget = SHUTDOWN_PHASE_TIMEOUT - Duration::from_secs(2);
        let deadline = tokio::time::Instant::now() + worker_budget;
        let mut tasks: FuturesUnordered<_> = std::mem::take(&mut *lock(&self.turns))
            .into_iter()
            .chain(lock(&self.memory_task).take())
            .chain(lock(&self.python_memory.task).take())
            .map(AbortOnDropHandle::new)
            .collect();
        let mut delegations = Vec::new();
        for session in self.sessions.lock().await.values() {
            if let Some(cancel) = &lock(&session.view).cancel {
                cancel.cancel();
            }
            for peer in lock(&session.peers).values() {
                peer.stop.cancel();
            }
            session.delegations.interrupt_all();
            delegations.push(session.delegations.clone());
        }
        // Consume each completion once. Dropping the remaining handles on
        // timeout or supervisor cancellation aborts every unfinished worker.
        loop {
            match tokio::time::timeout_at(deadline, tasks.next()).await {
                Ok(Some(Ok(()))) => {}
                Ok(Some(Err(error))) => eprintln!("gateway shutdown turn or memory worker failed: {error}"),
                Ok(None) => break,
                Err(_) => {
                    eprintln!("gateway shutdown timed out; aborting unfinished turn and memory workers");
                    break;
                }
            }
        }
        drop(tasks);
        let delegation_items: Vec<(String, ShutdownFuture)> = delegations
            .into_iter()
            .enumerate()
            .map(|(index, controls)| {
                (
                    format!("delegations[{index}]"),
                    Box::pin(async move {
                        controls.wait_idle().await;
                    }) as ShutdownFuture,
                )
            })
            .collect();
        let _ = await_shutdown_group(
            "delegations",
            SHUTDOWN_PHASE_TIMEOUT,
            delegation_items,
        )
        .await;
        self.close_python_memory_sessions().await;
        let _ = await_shutdown_phase("plugins", self.plugins.close()).await;
        // A concurrent bot deletion can still find each profile's workers
        // here until their exits have been confirmed.
        let profiles: Vec<_> = self.other_plugin_profiles.lock().await.values().cloned().collect();
        let profile_items: Vec<(String, ShutdownFuture)> = profiles
            .into_iter()
            .enumerate()
            .map(|(index, runtime)| {
                (
                    format!("other_plugin_profiles[{index}]"),
                    Box::pin(async move {
                        let _ = runtime.close().await;
                    }) as ShutdownFuture,
                )
            })
            .collect();
        let _ = await_shutdown_group(
            "other_plugin_profiles",
            SHUTDOWN_PHASE_TIMEOUT,
            profile_items,
        )
        .await;
    }

    /// Stop plugins of bots that were deleted, so their folders can be removed, and disabled ones.
    async fn retire_other_plugin_profiles(&self) {
        let roster = self.library.bots().ok().map(|bots| {
            bots.iter().filter_map(|bot| self.library.bot_profile(&bot.name).ok()).collect::<std::collections::HashSet<_>>()
        });
        let mut live = Vec::new();
        let mut gone = Vec::new();
        // An unreadable roster says nothing about which bots exist.
        self.other_plugin_profiles.lock().await.retain(|path, runtime| {
            let keep = roster.as_ref().is_none_or(|roster| roster.contains(path));
            if keep { live.push(runtime.clone()) } else { gone.push(runtime.clone()) }
            keep
        });
        for runtime in gone { runtime.unload().await; }
        for runtime in live { runtime.retire_stale().await; }
    }

    async fn plugin_runtime(&self, profile: &Path) -> Arc<mercury_engine::plugins::PluginRuntime> {
        if profile == self.library.root() {
            return self.plugins.clone();
        }
        self.other_plugin_profiles.lock().await.entry(profile.to_owned()).or_insert_with(|| {
            mercury_engine::plugins::PluginRuntime::new(profile.to_owned(), Some(self.provider()))
        }).clone()
    }

    fn has_session_capacity(sessions: &mut HashMap<String, Arc<LiveSession>>) -> bool {
        if sessions.len() >= MAX_SESSIONS {
            sessions.retain(|_, session| Arc::strong_count(session) > 1 || !Self::detached_idle(session));
        }
        sessions.len() < MAX_SESSIONS
    }

    fn detached_idle(session: &LiveSession) -> bool {
        !lock(&session.view).running && lock(&session.peers).is_empty() && !session.processes.has_running_jobs()
            && !session.delegations.has_running_jobs()
            && !lock(&session.member_controls).values().any(|controls| controls.has_running_jobs())
    }

    fn staged_switch_slot(session: &Arc<LiveSession>, peer: &Peer) -> bool {
        if Arc::strong_count(session) != 1 || lock(&session.view).running || session.processes.has_running_jobs()
            || session.delegations.has_running_jobs()
        {
            return false;
        }
        let peers = lock(&session.peers);
        let sole_peer = peers.len() == 1 && peers.contains_key(&peer.id);
        drop(peers);
        sole_peer
            && !lock(&session.member_controls)
                .values()
                .any(|controls| controls.has_running_jobs())
    }

    async fn session(&self, id: &str) -> std::result::Result<Arc<LiveSession>, RpcError> {
        let mut sessions = self.sessions.lock().await;
        self.open_session_locked(&mut sessions, id, None).await.map(|(session, _)| session)
    }

    async fn open_session_locked(
        &self,
        sessions: &mut HashMap<String, Arc<LiveSession>>,
        id: &str,
        staged_peer: Option<&Peer>,
    ) -> std::result::Result<(Arc<LiveSession>, Option<String>), RpcError> {
        if let Some(session) = sessions.get(id) {
            let bot = lock(&session.summary).bot.clone().filter(|name| !name.starts_with("group:"));
            let _bot_guard = if let Some(name) = bot.as_deref() {
                Some(self.try_bot_read_guard(name).await.ok_or_else(|| RpcError::new(
                    4001, "bot_deleting", "This bot is being deleted; retry after the operation completes",
                ))?)
            } else { None };
            return Ok((session.clone(), None));
        }
        let staged_slot = if !Self::has_session_capacity(sessions) && sessions.len() == MAX_SESSIONS {
            staged_peer.and_then(|peer| {
                sessions
                    .iter()
                    .find(|(_, session)| Self::staged_switch_slot(session, peer))
                    .map(|(id, _)| id.clone())
            })
        } else {
            None
        };
        if sessions.len() >= MAX_SESSIONS && staged_slot.is_none() {
            return Err(RpcError::new(
                4001,
                "session_limit",
                "Close an idle session before opening another (limit 64)",
            ));
        }
        let summary = self.library.session(id).map_err(|error|
            RpcError::new(4004, "not_found", format!("Cannot open session: {error:#}")))?;
        let bot = summary.bot.as_deref().filter(|name| !name.starts_with("group:"));
        let _bot_guard = if let Some(name) = bot {
            let guard = self.try_bot_read_guard(name).await.ok_or_else(|| RpcError::new(
                4001, "bot_deleting", "This bot is being deleted; retry after the operation completes",
            ))?;
            if !self.library.bots().map_err(RpcError::internal)?.iter().any(|bot| bot.name == name) {
                return Err(RpcError::new(4004, "not_found", "This bot no longer exists"));
            }
            Some(guard)
        } else { None };
        // The catalog lookup above already checked this folder; do not reload the catalog for it.
        let dir = summary.directory.clone();
        let mut settings = Settings::read(&dir).map_err(RpcError::internal)?;
        let relocated_from = settings.relocate_workspace(&dir, id);
        let changed = || provider_catalog::changed_provider(settings.model.clone().unwrap_or_default());
        let mut config = match &settings.model_endpoint {
            Some(selection) => selection.load(self.library.root(), &self.provider())
                .unwrap_or_else(|_| changed()),
            // Older grouped choices have no proof of their original billing scope.
            None if settings.generation_options.provider_group.is_some() => changed(),
            None => {
                let route = self.profile_model();
                settings.generation_options.provider_group = route.group;
                route.config
            }
        };
        // A Go session that carries no explicit selection (an older or non-desktop remote
        // client) takes the complete route saved with the active endpoint: protocol, catalog
        // base URL, reasoning field and reasoning efforts. A desktop-owned selection keeps its
        // protocol and only gains metadata it did not save.
        if config.kind.uses_catalog_route() {
            let route = self.provider_route();
            if settings.generation_options.api_protocol.is_none() {
                settings.generation_options.set_native_route(&route);
            } else {
                settings.generation_options.fill_native_route(&route);
            }
        }
        let workspace = settings.opening_workspace(&self.library, id).map_err(RpcError::internal)?;
        let actual_workspace = workspace.clone().unwrap_or_else(|| dir.join("workspace"));
        let profile = match summary.bot.as_deref() {
            Some(name) if !name.starts_with("group:") => self.library.bot_session_profile(name).map_err(RpcError::internal)?,
            _ => self.library.root().to_owned(),
        };
        let engine = if settings.channel_route.is_some() {
            if !mercury_engine::has_conversation(&dir).map_err(RpcError::internal)? {
                return Err(RpcError::new(4004, "not_found", "The channel conversation is missing"));
            }
            Session::open_channel(&dir, &profile)
        } else if settings.is_telegram_session() {
            Session::open_text_only(&dir, workspace.as_deref(), &profile)
        } else if settings.source == "scheduled" {
            Session::open_scheduled(&dir, &actual_workspace, &profile)
        } else {
            let enrolled = self.selected_memory_for(&summary).await.native();
            Session::open_for_profile_with_enrollment(&dir, workspace.as_deref(), &profile, enrolled)
        };
        let mut engine = engine.map_err(|e| {
                RpcError::new(
                    4001,
                    "session_busy",
                    format!("Could not open session: {e:#}"),
                )
            })?;
        engine.set_optimization_plugin(self.optimization_plugin);
        engine.set_image_plugin(self.image_plugin);
        engine.set_plugin_tools(self.plugin_tools.clone());
        // Opening the engine now holds the same conversation lock as workspace remapping.
        if matches!(&summary.source, mercury_library::SessionSource::Upstream { .. }) && settings.source != "scheduled" {
            settings.verify_import_workspace(&self.library, &summary, workspace.as_deref())?;
        }
        let processes = engine.enable_local_processes(id).map_err(RpcError::internal)?;
        let delegations = engine.delegation_controls();
        delegations.set_paused(self.delegation_paused.load(Ordering::SeqCst));
        if operator_conversation(&summary, &settings) {
            engine.allow_terminal_checkpoints(id);
        }
        if !settings.is_telegram_session() {
            engine.set_plugin_runtime(self.plugin_runtime(&profile).await);
        }
        // Canonical Bot Chat: roster protocol + message_agent DM tool gate.
        if summary.title == mercury_library::BOT_CHAT_TITLE
            && let Some(name) = summary.bot.as_deref().filter(|name| !name.starts_with("group:"))
        {
            engine.set_bot_chat(name.to_owned());
        }
        settings.cwd = Some(actual_workspace);
        if settings.source.is_empty() {
            settings.source = "rust".into();
        }
        let history = engine.history().clone();
        let writer = engine.writer();
        let authority = Authority::recover(&writer, &dir, &settings, relocated_from.as_deref(), history.turns.len(), self.hosted_rooms).map_err(RpcError::internal)?;
        let process_epoch = authority.source_rewinds.iter().rev().find_map(|rewind| rewind.process_epoch()).unwrap_or(0);
        engine.set_process_rewind_epoch(process_epoch);
        let generation = authority.generation.max(history.turns.len() as u64).max(settings.execution_generation);
        if let Some(model) = &settings.model {
            config.model.clone_from(model);
        }
        let session = Arc::new(LiveSession {
            plugin_tools: self.plugin_tools.clone(),
            summary: StdMutex::new(summary),
            dir,
            profile_root: profile,
            settings: StdMutex::new(settings.clone()),
            config: StdMutex::new(config),
            pending_rotation: StdMutex::new(None),
            writer,
            engine: Arc::new(Mutex::new(engine)),
            processes,
            delegations,
            member_engines: Mutex::new(HashMap::new()),
            member_controls: StdMutex::new(HashMap::new()),
            peers: StdMutex::new(HashMap::new()),
            view: StdMutex::new(View {
                history,
                running: false,
                generation,
                revision: generation * 2 + settings.metadata_revision,
                started: None,
                cancel: None,
                current_admission: None,
                admission_cursor: 0,
                queued_claim_failure: None,
                turn_approval_mode: None,
                corrections: None,
                correction_receipts: VecDeque::new(),
                clarifications: BTreeMap::new(),
                approvals: BTreeMap::new(),
                authority,
                replay_epoch: new_id(),
                run_updates: None,
                sequence: 0,
                replay: VecDeque::new(),
                replay_bytes: 0,
                evicted_through: 0,
                mutations: VecDeque::new(),
            }),
        });
        sessions.insert(id.into(), session.clone());
        Ok((session, staged_slot))
    }

    fn emit(&self, session: &LiveSession, kind: &str, payload: Value) {
        let id = lock(&session.summary).id.clone();
        let mut view = lock(&session.view);
        self.emit_locked(session, &id, &mut view, kind, payload);
    }

    fn emit_locked(&self, session: &LiveSession, id: &str, view: &mut View, kind: &str, payload: Value) {
        self.emit_scoped_locked(session, id, view, kind, payload, EventScope::ActiveAdmission);
    }

    fn emit_group_round_settlement_locked(
        &self, session: &LiveSession, id: &str, view: &mut View, round: Option<OpenGroupRound<'_>>,
    ) {
        if let Some(OpenGroupRound(round)) = round
            && let Some(outcome) = view.authority.group_round(round, view.running)
            && outcome.settled()
        {
            self.emit_scoped_locked(session, id, view, "group.round.settled", outcome.value(round), EventScope::Session);
        }
    }

    fn emit_scoped_locked(
        &self,
        session: &LiveSession,
        id: &str,
        view: &mut View,
        kind: &str,
        payload: Value,
        scope: EventScope,
    ) {
        // Every way a native request ends is announced here; a remote prompt for it must end too.
        let ended: Vec<String> = match kind {
            "approval.settled" | "clarify.settled" => payload["request_id"].as_str().map(str::to_owned).into_iter().collect(),
            "approval.cancelled" => payload["request_ids"].as_array().into_iter().flatten()
                .filter_map(|id| id.as_str().map(str::to_owned)).collect(),
            _ => Vec::new(),
        };
        self.messaging.close_requests(id, &ended);
        view.sequence += 1;
        if let Some(updates) = &view.run_updates {
            let _ = updates.send(());
        }
        let mut params = json!({"type":kind,"session_id":id,"payload":payload,
            "seq":view.sequence,"replay_epoch":view.replay_epoch,"authority_epoch":self.authority_epoch,"execution_generation":view.generation});
        if matches!(scope, EventScope::ActiveAdmission)
            && let Some(admission) = &view.current_admission
        {
            params["admission_id"] = json!(admission);
            if let Some(member) = view.authority.receipts.iter().rev()
                .find(|receipt| &receipt.id == admission).and_then(|receipt| receipt.group.as_ref())
            {
                member.attribute(&mut params);
            }
        }
        let size = params.to_string().len();
        if size <= MAX_REPLAY_BYTES {
            view.replay_bytes += size;
            view.replay.push_back(params.clone());
        } else {
            view.evicted_through = view.sequence;
        }
        while view.replay.len() > MAX_REPLAY_EVENTS || view.replay_bytes > MAX_REPLAY_BYTES {
            if let Some(event) = view.replay.pop_front() {
                view.replay_bytes -= event.to_string().len();
                view.evicted_through = view.evicted_through.max(event["seq"].as_u64().unwrap_or(0));
            }
        }
        let frame: Arc<str> = json!({"jsonrpc":"2.0","method":"event","params":params}).to_string().into();
        // Queueing is synchronous and ordered with the view.  A lagging subscription
        // is isolated by SocketEvents; it must not close the whole peer connection.
        for peer in lock(&session.peers).values() {
            let frame = if peer.scoped() {
                json!({"jsonrpc":"2.0","method":"event","params":project_event(&params, true)}).to_string().into()
            } else {
                frame.clone()
            };
            peer.events.publish(id, frame, || {
                json!({"jsonrpc":"2.0","method":"event","params":{
                    "type":"session.replay_gap","session_id":id,
                    "payload":{"latest_seq":view.sequence,"replay_epoch":view.replay_epoch,
                        "snapshot_required":true,"reason":"backpressure"}
                }}).to_string().into()
            });
        }
    }

    fn session_audience(&self, summary: &SessionSummary) -> Value {
        if summary.member_readable == Some(false) {
            return json!({"kind":"retired"});
        }
        match self.library.active_roster_audience(summary) {
            Ok(Some(audience)) => json!(audience),
            Err(_) => json!({"kind":"retired"}),
            Ok(None) => match &summary.project_id {
                Some(project) => json!({"kind":"project","project_id":project}),
                None => json!({"kind":"general"}),
            },
        }
    }

    fn info(&self, session: &LiveSession) -> Value {
        self.info_for(session, None)
    }

    fn info_for(&self, session: &LiveSession, peer: Option<&Peer>) -> Value {
        let configured_approval_mode = session.configured_approval_mode();
        let summary = lock(&session.summary);
        let settings = lock(&session.settings);
        let config = lock(&session.config);
        let view = lock(&session.view);
        let mut info = self.session_info(&summary, &settings, &config, &view);
        if let Some(peer) = peer {
            approval_hint(&mut info, peer, &summary, &settings);
        }
        with_approval_mode(info, &view, &configured_approval_mode)
    }

    fn session_info(&self, summary: &SessionSummary, settings: &Settings, config: &Config, view: &View) -> Value {
        let provider = provider_name(
            config,
            settings.model_endpoint.as_ref().and_then(|endpoint| endpoint.id.as_deref()),
            settings.generation_options.provider_group.as_deref(),
        );
        let provider_changed = config.cliproxyapi.as_ref()
            .and_then(|options| options.imported.as_ref())
            .and_then(|profile| profile.error.as_deref()) == Some(provider_catalog::PROVIDER_CHANGED);
        let mut info = json!({ "desktop_protocol":PROTOCOL,"version":concat!(env!("CARGO_PKG_VERSION"),"-rust"),
            "model":config.model,"provider":provider,"provider_kind":config.kind,"direct_codex":mercury_engine::models::direct_codex(config),"profile_id":self.profile_id,"profile_name":self.profile_name,
            "title":summary.title,"source":settings.source,"stored_session_id":summary.id,"hidden":summary.hidden,"archived":summary.archived,
            "project_id":summary.project_id,"generation_options":settings.generation_options,"cwd":settings.cwd.as_ref().map(|p|p.to_string_lossy().to_string()).unwrap_or_default(),
            "running":view.running,"pending":view.authority.pending(&self.profile_id, &summary.id, self.authority_epoch),"execution_generation":view.generation,"revision":view.revision,
            "turn_started_at":view.started,"started_at":epoch_time(&summary.created_at),
            "yolo":false,"tools":{"rust":if settings.is_telegram_session() { vec![] } else { tool_names() }},"skills":{},"mcp_servers":[],
            "terminal_backend":"rust","replay_epoch":view.replay_epoch,"last_sequence":view.sequence,
            "credential_warning": if provider_changed {
                Some(provider_catalog::PROVIDER_CHANGED)
            } else if config.api_key.is_empty() && config.base_url.contains("openrouter.ai") {
                Some("Set MERCURY_API_KEY or OPENROUTER_API_KEY before starting the gateway")
            } else { None }
        });
        // A messaging chat's own route can override the profile's model, so a viewer that
        // opened the chat reads what its next turn runs instead of the profile default.
        if let Some(route) = settings.channel_route.as_deref()
            && let Some(model) = self.messaging.channel_model(self, route)
        {
            info["channel_model"] = model;
        }
        info
    }

    fn snapshot(&self, session: &LiveSession, peer: &Peer, omit: bool) -> Value {
        let configured_approval_mode = session.configured_approval_mode();
        let summary = lock(&session.summary);
        let settings = lock(&session.settings);
        let config = lock(&session.config);
        let view = lock(&session.view);
        let mut snapshot = self.snapshot_locked(peer, omit, &configured_approval_mode, &summary, &settings, &config, &view);
        delegation_snapshot(session, peer, &mut snapshot);
        snapshot
    }

    /// The resume path already owns the locks through `view`; do not reacquire
    /// them between choosing a replay cut and registering the subscription. The saved
    /// approval mode is read before those locks are taken.
    fn snapshot_locked(
        &self,
        peer: &Peer,
        omit: bool,
        configured_approval_mode: &str,
        summary: &SessionSummary,
        settings: &Settings,
        config: &Config,
        view: &View,
    ) -> Value {
        let mut info = self.session_info(summary, settings, config, view);
        approval_hint(&mut info, peer, summary, settings);
        let info = with_approval_mode(info, view, configured_approval_mode);
        let id = summary.id.clone();
        let messages = transcript(&id, &view.history, Some(&view.authority));
        let can_view_requests = self.can_view_replay_approvals(peer, summary);
        let prompts: Vec<_> = view.approvals.values()
            .filter(|approval| can_view_requests && (!peer.scoped() || !matches!(&approval.action, ApprovalAction::Identity { .. })))
            .map(|approval| approval.payload.clone()).collect();
        let pending = can_view_requests.then(|| live_tool_approvals(&view.approvals).next().map(|(_, approval)| &approval.payload)).flatten();
        let mut result = json!({"session_id":id,"stored_session_id":id,"message_count":messages.len(),
            "messages":if omit {vec![]} else {messages},"info":info,"running":view.running,
            "messages_omitted":omit,"open_requests":view.clarifications.values().filter(|_| can_view_requests).map(|question|&question.payload).collect::<Vec<_>>(),"pending_approval":pending,
            "turn_started_at":view.started});
        if peer.canonical {
            result["authority_epoch"] = json!(self.authority_epoch);
            result["project_id"] = json!(summary.project_id);
            result["audience"] = self.session_audience(&summary);
            result["roster_audience"] = json!(summary.roster_audience);
            if let Some(actor) = peer.member {
                result["scope_id"] = json!(self.member_session_scope(actor.profile(), &summary).ok());
            }
            result["replay_epoch"] = json!(view.replay_epoch);
            result["last_sequence"] = json!(view.sequence);
            result["subscription_id"] = json!(format!("{}:{id}", peer.id));
            result["revision"] = json!(view.revision);
            result["execution_generation"] = json!(view.generation);
            result["pending"] = view.authority.pending(&self.profile_id, &id, self.authority_epoch);
            result["latest_receipt"] = json!(view.authority.receipts.iter().rev().find(|r| r.status == "terminal").map(|r| r.value(&self.profile_id, &id, self.authority_epoch, true)));
            if !omit {
                let mut history = view.history.clone();
                history.clear_provider_continuations();
                for turn in &mut history.turns { turn.context.clear(); }
                result["native_history"] = json!(history);
            }
            result["prompts"] = json!(prompts);
        }
        result
    }

    async fn can_execute_hosted_rooms(&self, peer: &Peer) -> bool {
        if !self.hosted_rooms {
            return false;
        }
        if peer.canonical && peer.local_native && !peer.scoped() {
            return true;
        }
        let Some(grant) = peer.peer_route().filter(|grant| grant.hosted_room) else {
            return false;
        };
        let Ok(session) = self.session(&grant.session_id).await else {
            return false;
        };
        lock(&session.view).authority.route.check_peer(grant, self.hosted_rooms).is_ok()
    }

    fn allows_method(&self, peer: &Peer, method: &str) -> bool {
        if peer.peer_route().is_some() {
            return permissions::handshake(method)
                || matches!(method, "rpc.discover" | "runtime.describe" | "peer.submit" | "peer.result" | "peer.cancel");
        }
        if method == "a2a.forward" {
            return self.forward.is_some() && peer.canonical && peer.local_native
                && !peer.scoped() && peer.member.is_none();
        }
        if matches!(method, "peer.submit" | "peer.result" | "peer.cancel") {
            return false;
        }
        if matches!(method, "delegation.list" | "delegation.cancel") {
            return can_read_delegations(peer);
        }
        if matches!(method, "session.route" | "session.handoff" | "room.handoff") {
            return peer.canonical && peer.local_native && !peer.scoped()
                && (method != "room.handoff" || self.hosted_rooms);
        }
        (self.mount.is_empty() || method != "profiles.create")
            && peer.grant().is_none_or(|grant| {
                permissions::handshake(method) || permissions::operation(method)
                    .is_some_and(|op| grant.operations.contains(&op))
            })
    }

    fn discover(&self, peer: &Peer) -> Value {
        let protocols = if peer.scoped() { vec![PROTOCOL] } else { vec!["legacy", PROTOCOL] };
        let methods: Vec<_> = static_methods()
            .filter(|method| self.discovers_static_method(method))
            .filter(|method| peer.member.is_none_or(|actor| self.member_discovers(&actor, method)))
            .chain(self.forward.as_ref().map(|_| "a2a.forward"))
            .map(str::to_owned)
            .chain(self.messaging.stock_methods().into_iter().filter(|_| peer.member.is_none()))
            .chain(self.worker_methods(peer).iter().copied().map(str::to_owned))
            .chain(self.history_methods(peer).iter().copied().map(str::to_owned))
            .chain(self.messaging_plugin_methods(peer).iter().copied().map(str::to_owned))
            .filter(|method| peer.advertises(method)).filter(|method| self.allows_method(peer, method)).collect();
        let mut result = json!({"implementation":"mercury","version":env!("CARGO_PKG_VERSION"),"protocols":protocols,
            "methods":methods,"limitations":["one running turn per session","event replay is bounded to the current process"]});
        if methods.iter().any(|method| method == "pdf.attach") {
            result["pdf.attach"] = json!({"max_inline_bytes":methods::PDF_INLINE_MAX_BYTES,
                "max_path_bytes":methods::PDF_MAX_BYTES});
        }
        result
    }

    fn discovers_static_method(&self, method: &str) -> bool {
        (self.auth.teams.installed() || !teams::METHODS.contains(&method))
            && (method != "pdf.attach"
                || self.document_plugin.is_some_and(|plugin| (plugin.available)()))
    }

    async fn submit(self: &Arc<Self>, params: &Value, peer: &Peer) -> RpcResult {
        let scope = client_scope(Some(peer), params, params["submission_id"].as_str())?;
        Box::pin(self.submit_chat(params, Some(peer), peer.verified_identity.clone(), scope)).await
    }

    fn check_rpc_profile(&self, method: &str, params: &Value) -> Result<(), RpcError> {
        let label = optional_string(params, "profile")?;
        let explicit = optional_string(params, "profile_id")?;
        let nested = optional_string(&params["ref"], "profile_id")?;
        // Relay and worker RPCs use profile fields as delivery targets or claim
        // identities. Their handlers validate those fields, not this routing gate.
        if !matches!(method, "bot_relay.deliver" | "bot_delivery.list" | "bot_relay.cancel" | "bot_relay.settle" | "worker.register" | "worker.adopt" | "worker.persist")
            && (label.is_some_and(|p| p != self.profile_name && p != self.profile_id)
                || [explicit, nested].into_iter().flatten().any(|p| p != self.profile_id))
        {
            return Err(RpcError::new(4001, "unsupported_profile", "This gateway serves a different profile"));
        }
        Ok(())
    }

    async fn dispatch(self: &Arc<Self>, method: &str, params: &Value, peer: &Peer) -> RpcResult {
        let denied = || RpcError::new(4403, "permission_denied", "Permission denied");
        let bound_profile = peer.principal.as_ref()
            .map_or(cfg!(test), |principal| principal.profile == self.profile_id);
        if !bound_profile || !self.allows_method(peer, method) {
            return Err(denied());
        }
        if teams::METHODS.contains(&method) {
            return self.teams_method(method, params, peer).await;
        }
        let roster = roster_sessions::METHODS.contains(&method);
        if let Some(actor) = peer.member && !roster {
            self.authorize_member_rpc(&actor, method, params)?;
        }
        params
            .as_object()
            .ok_or_else(|| RpcError::invalid("params must be an object"))?;
        let operation = permissions::operation(method);
        if let Some(grant) = peer.grant() && operation.is_some_and(|op| op != SessionOperation::Discover) {
            let id = required_string(params, "session_id")?;
            let nested = optional_string(&params["ref"], "session_id")?;
            if !grant.sessions.contains(id) || nested.is_some_and(|session| session != id) {
                return Err(denied());
            }
        }
        self.check_rpc_profile(method, params)?;
        let scoped_action = peer.scoped()
            && matches!(operation, Some(SessionOperation::Submit | SessionOperation::Control));
        let scoped_peer = scoped_action.then(|| Peer { allow_unattached: true, ..peer.clone() });
        let peer = scoped_peer.as_ref().unwrap_or(peer);
        let _operation = drain::starts_operation(method, params["action"].as_str())
            .then(|| self.admit_operation()).transpose()?;
        if roster {
            return self.roster_method(method, params, peer).await;
        }
        if method == "shell.exec" {
            return shell_exec::exec(self, params, peer).await;
        }
        match method {
            "ping" => Ok(json!({"pong":true})),
            "gateway.ping" => Ok(json!({"ok":true})),
            "runtime.describe" => {
                let mut result = json!({"instance_id":self.instance_id,"profile_id":self.profile_id,"authority_epoch":self.authority_epoch,"capabilities":RUNTIME_CAPABILITIES,"skin":{}});
                result["hosted_room_execution"] = json!(self.can_execute_hosted_rooms(peer).await);
                if !peer.scoped() {
                    result["session_create"] = json!({"sources":["cli","tui","gui","acp","tool","oneshot"],"parameters":["request_id","source","cwd","model","provider","title","cols"]});
                }
                Ok(result)
            },
            "rpc.discover" => Ok(self.discover(peer)),
            "gateway.capabilities" => Ok(json!({"per_session_exclusive_submit":true,
                "client_mcp":client_mcp_enabled(peer),
                "hosted_room_execution":self.can_execute_hosted_rooms(peer).await})),
            "client.capabilities" => Ok(
                json!({"server_requests":[],"declines_not_shown":false,"canonical_clarify_batch":false}),
            ),
            "client.hello" => self.client_hello(params, peer).await,
            "cron.chat" => {
                if !peer.canonical { return Err(RpcError::unsupported("A native session is required")); }
                let id = required_string(params, "job_id")?;
                let job = self.scheduler.jobs().map_err(RpcError::internal)?.into_iter().find(|job| job.id == id)
                    .ok_or_else(|| RpcError::new(4004, "not_found", "Scheduled job not found"))?;
                let session = scheduler::routine_for(self, &job.id, job.title()).await.map_err(RpcError::internal)?;
                let sid = lock(&session.summary).id.clone();
                Ok(json!({"session_id":sid}))
            }
            "cron.trigger" => {
                if !peer.canonical { return Err(RpcError::unsupported("A native session is required")); }
                let id = required_string(params, "job_id")?;
                let request_id = required_string(params, "request_id")?;
                let claim = {
                    let _admissions = lock(&self.admissions);
                    self.require_admission()?;
                    self.scheduler.claim_gateway_now(id, request_id, chrono::Utc::now()).map_err(RpcError::internal)?
                };
                self.scheduler_notify.notify_one();
                let run = tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        let run = self.scheduler.runs(id)?.into_iter().find(|run| run.id == claim.run.id).context("Run no longer exists")?;
                        if run.gateway_session.is_some() || !run.status.live() { return Ok::<_, anyhow::Error>(run); }
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }).await.map_err(|_| RpcError::internal("Scheduler has not bound this run yet; retry with the same request_id"))?.map_err(RpcError::internal)?;
                Ok(json!({"run_id":run.id,"session_id":run.gateway_session,"status":run.status,"error":run.error,
                    "delivery":run.delivery}))
            }
            "peer.submit" => self.submit_peer(params, peer.peer_route().ok_or_else(denied)?).await,
            "peer.result" => self.peer_result(params, peer.peer_route().ok_or_else(denied)?).await,
            "peer.cancel" => self.cancel_peer(params, peer.peer_route().ok_or_else(denied)?).await,
            "a2a.forward" => {
                let forward = self.forward.as_ref().ok_or_else(denied)?;
                forward(params).await.map_err(|_| RpcError::new(
                    4001, "a2a_forward_failed", "The configured peer could not complete the request",
                ))
            }
            "session.route" => self.session_route_rpc(params).await,
            "session.handoff" => self.handoff_route(params).await,
            "room.handoff" => self.handoff_hosted_room(params).await,
            "session.create" => self.create(params, peer).await,
            "session.list" | "session.active_list" => {
                self.list(params, peer, method == "session.active_list")
                    .await
            }
            "session.resume" | "session.activate" => self.resume(params, peer).await,
            "session.branch" => self.branch(params, peer, false).await,
            "session.branch_whole" => self.branch(params, peer, true).await,
            "session.history" => {
                let session = self.resolve(params).await?;
                let sid = lock(&session.summary).id.clone();
                let view = lock(&session.view);
                let messages = transcript(&sid, &view.history, Some(&view.authority));
                Ok(json!({"count":messages.len(),"messages":messages}))
            }
            "session.info" => {
                let session = self.resolve(params).await?;
                Ok(self.info_for(&session, Some(peer)))
            }
            "session.status" => {
                let session = self.resolve(params).await?;
                let view = lock(&session.view);
                Ok(json!({"output":if view.running {"Running"} else {"Idle"}}))
            }
            "session.transcript" if params["archived_tools"] == true || params.get("tool_result_ref").is_some() => {
                let session = self.resolve(params).await?;
                let sid = lock(&session.summary).id.clone();
                let view = lock(&session.view);
                archived_tools::page(&self.profile_id, &sid, &view.history, &view.authority.transcript_gaps(), params)
            }
            "session.export" => {
                let format = session_export::format(params).map_err(RpcError::invalid)?;
                let redact = match params.get("redact") {
                    None | Some(Value::Null) => false,
                    Some(value) => value
                        .as_bool()
                        .ok_or_else(|| RpcError::invalid("redact must be a boolean"))?,
                };
                let session = self.resolve(params).await?;
                let info = self.info(&session);
                let sid = lock(&session.summary).id.clone();
                let messages = {
                    let view = lock(&session.view);
                    transcript(&sid, &view.history, Some(&view.authority))
                };
                let document = session_export::document(&sid, &info, messages);
                Ok(session_export::render(&sid, format, redact, document))
            }
            "session.transcript" => {
                let session = self.resolve(params).await?;
                let sid = lock(&session.summary).id.clone();
                stored_transcript_page(&self.library, &sid, params, &session)
            }
            "session.stats" => {
                let session = self.resolve(params).await?;
                let info = self.info(&session);
                let sid = lock(&session.summary).id.clone();
                let counts = {
                    let view = lock(&session.view);
                    session_stats::Counts::read(&view.history, &view.authority)
                };
                Ok(counts.document(&sid, &info))
            }
            "session.events.since" => self.replay(params, peer).await,
            "session.events.stats" => self.events_stats().await,
            "file.attach" => self.attach_file(params,peer).await,
            "prompt.submit" => self.submit(params, peer).await,
            "prompt.background" => self.submit_background_rpc(params, peer).await,
            "prompt.resume_parked" => self.resume_parked(params, peer).await,
            "prompt.resume_queue" => self.resume_queue(params, peer).await,
            "prompt.resolve_unknown" => self.resolve_unknown(params, peer).await,
            "prompt.replace_queued" | "prompt.steer_queued" | "session.steer" | "session.redirect" | "clarify.respond" => {
                self.native_turn_control(method, params, peer).await
            }
            "session.control" => self.session_control(params, peer).await,
            "session.control.read" => self.session_control_read(params, peer).await,
            "prompt.receipt" => {
                let session = self.attached(params, peer).await?;
                let id = required_string(params, "admission_id")?;
                let sid = lock(&session.summary).id.clone();
                let receipt = lock(&session.view).authority.receipts.iter().find(|r| r.id == id).cloned()
                    .ok_or_else(|| RpcError::new(4004, "not_found", "Admission not retained; refetch session history"))?;
                let include = params["include_result"].as_bool().unwrap_or(false);
                let mut value = receipt.value(&self.profile_id, &sid, self.authority_epoch, include);
                if include && let Some(retention) = receipt.memory_retention {
                    let status = if let Some(capture) = receipt.capture.as_ref().filter(|capture| capture.memory_retention == Some(retention)) {
                        let summary = lock(&session.summary).clone();
                        let selected = self.selected_memory_for(&summary).await;
                        let active = lock(&session.view)
                            .authority
                            .source_moves
                            .last()
                            .and_then(|m| m.binding.clone())
                            .filter(|_| capture.receipt.is_some());
                        selected
                            .memory_retention_status(
                                active.as_ref().unwrap_or(&capture.binding),
                                &sid,
                                retention.request_id,
                            )
                            .unwrap_or(Some(
                                json!({"status":"unavailable","reason":"source_unavailable"}),
                            ))
                            .unwrap_or_else(|| json!({"status":"pending_source"}))
                    } else if receipt.status == "terminal" {
                        json!({"status":"unavailable","reason":"source_unavailable"})
                    } else {
                        json!({"status":"pending_source"})
                    };
                    value["memory_retention"] = status;
                }
                Ok(value)
            }
            "session.interrupt" | "prompt.cancel" => {
                self.interrupt(params, peer, method == "prompt.cancel")
                    .await
            }
            "catalog.session.set" | "catalog.session.move" | "catalog.session.move_pin" | "catalog.session.delete" | "catalog.archive_inactive" | "catalog.bot.delete" => self.catalog_edit(method,params,peer).await,
            "plugins.memory.sync" => self.sync_memory_plugin(peer).await,
            "plugins.memory.archive_search" => self.user_archive_search(params, peer).await,
            #[cfg(feature = "reliquary")]
            "plugins.memory.source_read" => self.read_protected_source(params, peer).await,
            "commands.catalog" => self.commands_catalog(params, peer).await,
            "slash.exec" => self.slash_exec(params, peer).await,
            "memory.providers" => self.python_memory_providers(peer).await,
            "memory.provider.set" => self.set_python_memory_provider(params, peer).await,
            "provider.get" => Ok(provider::get(self)),
            "provider.usage" => provider::usage(self).await,
            "provider.set" => {
                if !peer.provider_admin {
                    return Err(RpcError::new(
                        4403,
                        "permission_denied",
                        "Provider changes require the deployment token",
                    ));
                }
                provider::set(self, params).await
            }
            // Same gate as `provider.set`: a provider credential change
            // needs the provider-admin scope, never merely a canonical
            // session. Members never reach this arm (their classification
            // is ProviderAdministration, which member dispatch refuses).
            "model.save_key" | "model.disconnect" => {
                if !peer.provider_admin {
                    return Err(RpcError::new(
                        4403,
                        "permission_denied",
                        "Provider changes require the deployment token",
                    ));
                }
                if method == "model.save_key" {
                    self.model_save_key(params).await
                } else {
                    self.model_disconnect(params).await
                }
            }
            "process.list" | "process.kill" | "process.stop" => {
                let session = self.attached(params, peer).await?;
                let mut controls = vec![session.processes.clone()];
                controls.extend(lock(&session.member_controls).values().cloned());
                match method {
                    "process.list" => {
                        let mut rows: Vec<Value> = Vec::new();
                        for control in controls {
                            for row in control.list().await.map_err(RpcError::internal)? {
                                if !rows.iter().any(|existing| existing["session_id"] == row["session_id"]) { rows.push(row); }
                            }
                        }
                        Ok(json!({"processes":rows}))
                    }
                    "process.stop" => {
                        let mut ids = std::collections::BTreeSet::new();
                        for control in &controls {
                            for row in control.list().await.map_err(RpcError::internal)? {
                                if row["status"] == "running" && let Some(id) = row["session_id"].as_str() { ids.insert(id.to_owned()); }
                            }
                        }
                        let mut killed = 0;
                        for id in ids {
                            for control in &controls {
                                if let Some(result) = control.kill(&id).await.map_err(RpcError::internal)? {
                                    if result["status"] == "killed" { killed += 1; }
                                    break;
                                }
                            }
                        }
                        let delegations = if can_read_delegations(peer) {
                            session.delegations.cancel(None).map_err(RpcError::internal)?
                        } else { 0 };
                        Ok(json!({"killed":killed,"delegations":delegations}))
                    }
                    _ => {
                        let id = required_string(params, "process_id")?;
                        for control in controls {
                            if let Some(result) = control.kill(id).await.map_err(RpcError::internal)? { return Ok(result); }
                        }
                        Err(RpcError::new(4044, "not_found", "No such process in this conversation"))
                    }
                }
            }
            "delegation.list" | "delegation.cancel" => {
                let session = self.attached(params, peer).await?;
                let id = optional_string(params, "id")?;
                let cancelled = if method == "delegation.cancel" {
                    let id = required_string(params, "id")?;
                    session.delegations.cancel(Some(id)).map_err(RpcError::internal)?
                } else {
                    0
                };
                let results = session.delegations.list(id).iter().map(mercury_engine::subagents::outcome).collect::<Vec<_>>();
                Ok(json!({"results":results,"cancelled":cancelled}))
            }
            "approval.pending" => {
                let session = self.attached(params, peer).await?;
                let approvals: Vec<_> = lock(&session.view)
                    .approvals
                    .values()
                    .filter(|approval| !peer.scoped() || !matches!(&approval.action, ApprovalAction::Identity { .. }))
                    .map(|a| a.payload.clone())
                    .collect();
                Ok(json!({"approvals":approvals}))
            }
            "approval.received" => {
                let session = self.attached(params, peer).await?;
                let id = required_string(params, "request_id")?;
                let acknowledged = lock(&session.view).approvals.get(id).is_some_and(|approval| {
                    !peer.scoped() || !matches!(&approval.action, ApprovalAction::Identity { .. })
                });
                Ok(json!({"acknowledged":acknowledged}))
            }
            "approval.respond" => self.respond(params, peer).await,
            "request.answer" => self.request_answer(params, peer).await,
            method if method.starts_with("messaging.") && !peer.local_native => {
                Err(RpcError::new(4403, "permission_denied", "Messaging operations require the private profile client"))
            }
            "messaging.profile.settings" => Ok(json!({"connections":self.messaging.settings().await.map_err(RpcError::internal)?})),
            "messaging.profile.enrollment_begin" => {
                let name = required_string(params, "name")?;
                let ttl = params["ttl_ms"].as_i64().unwrap_or(300_000);
                Ok(json!(self.messaging.begin_enrollment(name, ttl).await.map_err(RpcError::internal)?))
            }
            "messaging.profile.enrollment_complete" => {
                let name = required_string(params, "name")?;
                let lease = required_string(params, "lease")?;
                let credential = messaging::EnrollmentCredential::new(required_string(params, "credential")?.to_owned())
                    .map_err(|_| RpcError::invalid("Invalid adapter credential"))?;
                self.messaging.complete_enrollment(self, name, lease, credential).await.map_err(RpcError::internal)?;
                Ok(json!({"verified":true}))
            }
            "messaging.profile.enable" => {
                let name = required_string(params, "name")?;
                let enabled = params["enabled"].as_bool().ok_or_else(|| RpcError::invalid("enabled is required"))?;
                self.messaging.enable(self, name, enabled).await.map_err(RpcError::internal)?;
                Ok(json!({"enabled":enabled}))
            }
            "messaging.profile.policy" => {
                let name = required_string(params, "name")?;
                let policy = serde_json::from_value(params["policy"].clone())
                    .map_err(|_| RpcError::invalid("Invalid adapter policy"))?;
                self.messaging.policy(name, policy).await.map_err(RpcError::internal)?;
                Ok(json!({"saved":true}))
            }
            "messaging.profile.pair" => {
                let paired = self.messaging.pairing(required_string(params, "name")?,
                    required_string(params, "code")?, None).await.map_err(RpcError::internal)?;
                Ok(json!({"paired":paired}))
            }
            "messaging.profile.pending_pairings" => {
                let name = required_string(params, "name")?;
                let pending = self.messaging.pending_pairings(name).await.map_err(RpcError::internal)?;
                Ok(json!({"pairings":pending}))
            }
            "messaging.profile.unpair" => {
                let removed = self.messaging.pairing(required_string(params, "name")?,
                    required_string(params, "actor")?, Some(required_string(params, "room")?))
                    .await.map_err(RpcError::internal)?;
                Ok(json!({"removed":removed}))
            }
            "messaging.status" => self.messaging.status(&self.profile_id).await.map_err(RpcError::internal),
            "messaging.bind_conversation" => {
                self.messaging.bind_conversation(required_string(params,"destination")?, required_string(params,"binding")?)
                    .await.map_err(RpcError::internal)?;
                Ok(json!({"bound":true}))
            }
            "messaging.bind_provisioned_destination" => {
                let id = |name| params[name].as_u64().and_then(|n| u32::try_from(n).ok())
                    .ok_or_else(|| RpcError::invalid(format!("{name} is required")));
                let route = self.messaging.bind_provisioned_destination(
                    self.library.root(), required_string(params, "connection")?,
                    required_string(params, "delivery")?, id("part")?, id("attempt")?,
                ).await.map_err(RpcError::internal)?;
                Ok(json!({"route":route}))
            }
            "messaging.wake_target" => {
                let target = serde_json::from_value(params["target"].clone())
                    .map_err(|error| RpcError::invalid(error.to_string()))?;
                self.messaging.set_wake_target(required_string(params,"connection")?, target)
                    .await.map_err(RpcError::internal)?;
                Ok(json!({"configured":true}))
            }
            "messaging.send" => {
                let id = self.messaging.manual_notification(required_string(params,"route")?,
                    required_string(params,"request_id")?, required_string(params,"text")?.to_owned())
                    .map_err(RpcError::internal)?;
                Ok(json!({"delivery_id":id}))
            }
            "messaging.restore_route" => {
                let route = required_string(params, "route")?.to_owned();
                let restored = self.messaging.restore_route(route).await.map_err(RpcError::internal)?;
                Ok(json!({"restored":restored}))
            }
            "messaging.resolve_delivery" => {
                let connection = required_string(params, "connection")?.to_owned();
                let delivery = required_string(params, "delivery")?.to_owned();
                let id = |name| params[name].as_u64().and_then(|n| u32::try_from(n).ok())
                    .ok_or_else(|| RpcError::invalid(format!("{name} is required")));
                let resolution = match required_string(params, "resolution")? {
                    "delivered" => messaging::DeliveryResolution::Delivered,
                    "discard" => messaging::DeliveryResolution::Discard,
                    _ => return Err(RpcError::invalid("resolution must be delivered or discard")),
                };
                let resolved = self.messaging.resolve(connection, delivery, id("part")?, id("attempt")?, resolution)
                    .await.map_err(RpcError::internal)?;
                Ok(json!({"resolved":resolved}))
            }
            "telegram.status" | "telegram.connect" | "telegram.disconnect" | "telegram.send" | "telegram.resolve_delivery" if !peer.local_native => {
                Err(RpcError::new(4403, "permission_denied", "Telegram setup and manual replies require the private profile client"))
            }
            "telegram.status" => {
                let mut status = self.telegram.status().await.map_err(RpcError::internal)?;
                if let Some(bot) = status["bot"]["id"].as_i64()
                    && let Some(issues) = status["work"]["issues"].as_array_mut()
                {
                    for issue in issues.iter_mut().filter(|issue| issue["stage"] == "turn_unknown") {
                        if let (Some(session), Some(update), Some(message)) = (issue["session_id"].as_str(), issue["update_id"].as_i64(), issue["message"].as_str())
                            && let Ok(session) = self.session(session).await
                            && let Some(receipt) = self.submission_receipt(&session, &telegram_host::submission_key(bot, update, message))
                                .or_else(|| self.submission_receipt(&session, &telegram_host::legacy_submission_key(bot, update)))
                        {
                            issue["admission_id"] = receipt["admission_id"].clone();
                            issue["execution_generation"] = receipt["execution_generation"].clone();
                        }
                    }
                }
                Ok(status)
            }
            "telegram.connect" => self.telegram.connect(Some(Arc::downgrade(self))).await.map_err(RpcError::internal),
            "telegram.disconnect" => self.telegram.disconnect().await.map_err(RpcError::internal),
            "telegram.resolve_delivery" => {
                let bot_id = params["bot_id"].as_i64().filter(|id| *id > 0)
                    .ok_or_else(|| RpcError::invalid("A positive bot_id is required"))?;
                let update_id = params["update_id"].as_i64().filter(|id| *id >= 0)
                    .ok_or_else(|| RpcError::invalid("A nonnegative update_id is required"))?;
                let attempt = params["attempt"].as_i64().filter(|n| *n > 0)
                    .ok_or_else(|| RpcError::invalid("A positive attempt is required"))?;
                let resolution = match required_string(params, "resolution")? {
                    "delivered" => mercury_telegram::DeliveryResolution::Delivered,
                    "discard" => mercury_telegram::DeliveryResolution::Discard,
                    _ => return Err(RpcError::invalid("resolution must be delivered or discard")),
                };
                if !self.telegram.resolve_delivery(bot_id, update_id, attempt, resolution).await.map_err(RpcError::internal)? {
                    return Err(RpcError::new(4001, "stale_delivery", "No uncertain Telegram delivery matches this attempt"));
                }
                Ok(json!({"resolved":true}))
            }
            "telegram.send" => {
                let user_id = params["user_id"].as_i64().filter(|id| *id > 0)
                    .ok_or_else(|| RpcError::invalid("user_id must be a positive Telegram user ID"))?;
                let text = required_string(params, "text")?;
                self.telegram.send(user_id, text.to_owned()).await.map_err(RpcError::internal)
            },
            "session.title" | "session.mutate" => {
                self.mutate(params, peer, method == "session.mutate").await
            }
            "session.cwd.set" => self.set_session_cwd(params, peer).await,
            "session.rewind.preview" => {
                require_recovery_owner(peer)?;
                let session = self.attached(params, peer).await?;
                self.rewind_preview(&session, params, peer).await
            }
            "session.close" => {
                let id = required_string(params, "session_id")?;
                let session = self.attached(params, peer).await?;
                let mut sessions = self.sessions.lock().await;
                let cleanup = peer.detach_viewer(&session, id, true);
                if Arc::strong_count(&session) == 2 && Self::detached_idle(&session) {
                    sessions.remove(id);
                }
                drop(session);
                drop(sessions);
                finish_session_close(cleanup).await;
                Ok(json!({"closed":true}))
            }
            "session.detach" => self.detach_session(params, peer).await,
            "session.account_usage" => self.account_usage(params).await,
            _ => {
                let Some((adapter, operation)) = self.messaging.stock_method(method) else {
                    return Box::pin(self.worker_or_profile_method(method, params, peer)).await;
                };
                if operation == "list" {
                    let connections = self.messaging.stock_connections(adapter).await.map_err(RpcError::internal)?;
                    return Ok(json!({"connections":connections}));
                }
                let _operation = self.admit_operation()?;
                let name = required_string(params, "name")?;
                let configuration = (adapter.configure)(self.library.root(), params["settings"].clone())
                    .map_err(|_| RpcError::invalid("Invalid messaging adapter settings"))?;
                let (revision, enabled) = if operation == "create" {
                    let enabled = match params.get("enabled") {
                        Some(value) => value.as_bool().ok_or_else(|| RpcError::invalid("Invalid enabled state"))?,
                        None => false,
                    };
                    (None, enabled)
                } else {
                    let revision = params["revision"].as_u64().ok_or_else(|| RpcError::invalid("revision is required"))?;
                    (Some(revision), false)
                };
                let connection = self.messaging
                    .save_stock(self, adapter, name, revision, enabled, configuration)
                    .await.map_err(RpcError::internal)?;
                Ok(json!(connection))
            }
        }
    }

    async fn resolve(&self, params: &Value) -> std::result::Result<Arc<LiveSession>, RpcError> {
        let id = required_string(params, "session_id")?;
        self.session(id).await
    }

    async fn resume(&self, params: &Value, peer: &Peer) -> RpcResult {
        let id = required_string(params, "session_id")?;
        let supplied_cursor = params["last_sequence"]
            .as_u64()
            .or_else(|| params["last_seen"].as_u64());
        let supplied_epoch = optional_string(params, "replay_epoch")?;
        let group_round = optional_string(params, "group_round_id")?;
        let omit = params["omit_messages"].as_bool().unwrap_or(false);
        let detach_others = params["detach_others"] == true;
        // The table stays locked while the destination and any reclaimed slot
        // change ownership. Request validation is complete before opening either.
        let mut sessions = self.sessions.lock().await;
        let (session, staged_slot) = self
            .open_session_locked(&mut sessions, id, detach_others.then_some(peer))
            .await?;
        let configured_approval_mode = session.configured_approval_mode();
        let snapshot = {
            let summary = lock(&session.summary);
            if let Some(actor) = peer.member {
                self.authorize_member_session(&actor, &summary, &["view_session"])?;
            }
            let can_view_requests = self.can_view_replay_approvals(peer, &summary);
            let settings = lock(&session.settings);
            let config = lock(&session.config);
            let view = lock(&session.view);
            let already_live = peer.events.is_live(id);
            let (remembered, missing_cutoff) = peer.events.take_replay(id);
            let (cursor, epoch, gap) = match (supplied_cursor, remembered.as_ref()) {
                (Some(cursor), _) => (Some(cursor), supplied_epoch, false),
                (None, _) if already_live => (None, None, false),
                (None, Some(position)) => (
                    Some(position.sequence), Some(position.epoch.as_str()), position.snapshot_required,
                ),
                (None, None) => (None, None, missing_cutoff || peer.events.has_gap(id)),
            };
            let mut snapshot_required = gap
                || cursor.is_some_and(|cursor| view.replay_requires_snapshot(cursor, epoch));
            let mut snapshot = self.snapshot_locked(peer, omit, &configured_approval_mode, &summary, &settings, &config, &view);
            if peer.canonical
                && let Some(round) = group_round.or_else(|| {
                    view.authority.implicit_group_round(view.current_admission.as_deref().filter(|_| view.running))
                })
                && let Some(outcome) = view.authority.group_round(round, view.running)
            {
                snapshot["group_round"] = outcome.value(round);
                snapshot["group_round_members"] = json!(view.round_members(round));
            }
            if peer.canonical && peer.check_native_route(&view).is_ok()
                && let Some(failure) = view.queued_claim_failure()
            {
                snapshot["queued_claim_failure"] = failure.clone();
            }
            if !already_live {
                let frames = match cursor {
                    Some(cursor) if !snapshot_required => view.replay_after(cursor).map(|event| {
                        let mut event = project_event(&visible_replay_event(event, can_view_requests), peer.scoped());
                        event["replayed"] = json!(true);
                        json!({"jsonrpc":"2.0","method":"event","params":event}).to_string().into()
                    }).collect::<Vec<Arc<str>>>(),
                    _ => Vec::new(),
                };
                let has_tail = !frames.is_empty();
                // Publication takes the same view lock. The writer releases
                // the new lane only after it sends the snapshot response.
                peer.subscribe(&session, id);
                if !peer.events.attach(id, frames) {
                    snapshot_required = true;
                } else if has_tail {
                    snapshot["replay_from_sequence"] = json!(cursor);
                }
            }
            if snapshot_required {
                snapshot["snapshot_required"] = json!(true);
                snapshot["truncated"] = json!(true);
            }
            delegation_snapshot(&session, peer, &mut snapshot);
            snapshot
        };

        if detach_others {
            for (previous, other) in sessions.iter().filter(|(previous, _)| previous.as_str() != id) {
                peer.unsubscribe(other, previous);
            }
            if let Some(staged) = staged_slot {
                sessions.remove(&staged);
            }
        }
        Ok(snapshot)
    }

    async fn attached(
        &self,
        params: &Value,
        peer: &Peer,
    ) -> std::result::Result<Arc<LiveSession>, RpcError> {
        let session = self.resolve(params).await?;
        if peer.canonical && !peer.allow_unattached && !lock(&session.peers).contains_key(&peer.id) {
            return Err(RpcError::new(
                4001,
                "not_attached",
                "Resume the session on this socket before controlling it",
            ));
        }
        Ok(session)
    }

    /// The staged upload a request names, resolved under the identity that submitted it.
    ///
    /// A member's descriptor resolves under that member's scope; every other caller
    /// resolves against the profile's own staging area. Resolution happens before the
    /// preview so a refused or unavailable source writes no blob.
    fn staged_source(
        &self,
        session: &LiveSession,
        peer: &Peer,
        params: &Value,
    ) -> std::result::Result<Option<PathBuf>, RpcError> {
        Ok(match params.get("staged_upload").filter(|value| !value.is_null()) {
            Some(descriptor) => Some(
                if let Some(member) = peer.member {
                    upload::resolve_scoped(&session.dir, member.member(), descriptor)
                } else {
                    upload::resolve_staged(self.library.root(), descriptor)
                }
                .map_err(|_| RpcError::invalid("Invalid or unavailable staged upload"))?,
            ),
            None => None,
        })
    }

    /// `session.detach {session_id, subscription_id, end_reason?}`: this peer hands the
    /// session back without closing it. A subscription this peer does not hold answers
    /// `detached:false` (upstream's mismatch verdict, never an error); a held one is
    /// dropped, so the peer can no longer submit, while the session keeps running for
    /// its other viewers or the next peer to resume it. With `end_reason` (a short
    /// snake_case label, as upstream stamps on the row) and no viewer left, an idle
    /// session is evicted like `session.close` — its stored row stays resumable.
    async fn detach_session(&self, params: &Value, peer: &Peer) -> RpcResult {
        let id = required_string(params, "session_id")?.to_owned();
        let subscription_id = required_string(params, "subscription_id")?.to_owned();
        let end_reason = optional_string(params, "end_reason")?;
        if let Some(reason) = end_reason {
            let valid = reason.len() <= 32
                && reason.chars().next().is_some_and(|c| c.is_ascii_lowercase())
                && reason.chars().all(|c| c.is_ascii_lowercase() || c == '_');
            if !valid {
                return Err(RpcError::invalid("end_reason must be a short snake_case label"));
            }
        }
        let refused = json!({"session_id":id,"subscription_id":subscription_id,"detached":false});
        // Hold the session-table lock across the subscription check, the
        // unsubscribe, and the idle check + removal (as `session.close`
        // does). `session.resume` opens sessions under the same lock, so
        // another client cannot resume the session between the idle check
        // and the removal and then lose its live object to the eviction.
        let mut sessions = self.sessions.lock().await;
        let Some(session) = sessions.get(&id).cloned() else {
            return Ok(refused);
        };
        if subscription_id != format!("{}:{id}", peer.id)
            || !lock(&session.peers).contains_key(&peer.id)
        {
            return Ok(refused);
        }
        let cleanup = peer.detach_viewer(&session, &id, end_reason.is_some());
        if end_reason.is_some()
            && Arc::strong_count(&session) == 2
            && Self::detached_idle(&session)
        {
            sessions.remove(&id);
        }
        drop(session);
        drop(sessions);
        finish_session_close(cleanup).await;
        Ok(json!({"session_id":id,"subscription_id":subscription_id,"detached":true}))
    }

    /// `session.account_usage {session_id}`: the account blocks for the route this
    /// session runs, in upstream's `SessionAccountUsage` shape. Mercury tracks no
    /// per-session provider usage and has no Nous account view, so only fields the
    /// session's own route can source are filled: OpenCode Go window lines when the
    /// route is OpenCode Go, and `nous_route` from the route itself (a `nous/` model
    /// or the Nous inference host, upstream's rule). Everything else stays empty or
    /// null rather than a fabricated zero.
    async fn account_usage(&self, params: &Value) -> RpcResult {
        let session = self.resolve(params).await?;
        let config = lock(&session.config).clone();
        let nous_route = config.model.starts_with("nous/")
            || config.base_url.to_ascii_lowercase().contains("inference-api.nousresearch.com");
        let mut lines = Vec::new();
        if config.kind.is_opencode_go()
            && let Ok(usage) = mercury_engine::models::opencode_go_usage(config).await
        {
            for (label, window) in [
                ("Rolling", usage.rolling),
                ("Weekly", usage.weekly),
                ("Monthly", usage.monthly),
            ] {
                if let Some(window) = window {
                    let mut line = format!("{label} window");
                    if let Some(percent) = window.percent {
                        line.push_str(&format!(": {percent:.0}% used"));
                    }
                    if let Some(resets_at) = &window.resets_at {
                        line.push_str(&format!(" (resets {resets_at})"));
                    }
                    if window.percent.is_some() || window.resets_at.is_some() {
                        lines.push(line);
                    }
                }
            }
        }
        Ok(json!({"lines":lines,"nous_lines":[],"nous_route":nous_route,"nous_usage":Value::Null}))
    }

    fn profile_default_chat(params: &Value, peer: &Peer) -> Result<(bool, bool), RpcError> {
        let flag = |name: &str| match &params[name] {
            Value::Null => Ok(false),
            Value::Bool(value) => Ok(*value),
            _ => Err(RpcError::invalid(format!("{name} must be boolean"))),
        };
        let hidden = flag("hidden")?;
        let follow = flag("follow_profile_config")?;
        if !hidden && !follow { return Ok((false, false)); }
        if !follow {
            return Err(RpcError::unsupported("Hidden chats require follow_profile_config"));
        }
        if !peer.legacy_owner(permissions::SocketAuth::DirectLocalToken) {
            return Err(RpcError::unsupported(
                "Profile-default chats require the direct local profile owner",
            ));
        }
        if ["model", "provider", "generation_options", "reasoning_effort"].iter().any(|key| !params[*key].is_null()) {
            return Err(RpcError::unsupported(
                "Profile-default chats cannot override model, provider, or generation options",
            ));
        }
        Ok((hidden, true))
    }

    fn validate_create_options(params: &Value, peer: &Peer) -> Result<(bool, bool), RpcError> {
        reject_options(
            params,
            &[
                "messages",
                "parent_session_id",
                "reasoning",
                "toolsets",
                "skills",
                "base_url",
                "api_key",
                "max_turns",
                "client_env",
                "editor",
                "run_budget",
                "row_cwd",
            ],
        )?;
        for name in [
            "room_plumbing",
            "yolo",
            "safe_mode",
            "ignore_rules",
            "ignore_user_config",
            "checkpoints",
            "accept_hooks",
            "pass_session_id",
            "close_on_disconnect",
        ] {
            if params[name].as_bool() == Some(true) {
                return Err(RpcError::unsupported(format!(
                    "session.create option {name} is not supported"
                )));
            }
        }
        if params["fast"].as_bool() == Some(true)
            || optional_string(params, "service_tier")?.is_some()
        {
            return Err(RpcError::unsupported(
                "Service tier selection is not implemented by this provider runtime",
            ));
        }
        Self::profile_default_chat(params, peer)
    }

    async fn create(self: &Arc<Self>, params: &Value, peer: &Peer) -> RpcResult {
        let (hidden, follow) = Self::validate_create_options(params, peer)?;
        let provider_name = optional_string(params, "provider")?.unwrap_or_default();
        let mut provider = self.select_model_provider(provider_name, peer.local_native)?;
        let title = optional_string(params, "title")?
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("New conversation");
        if title.chars().count() > 200 {
            return Err(RpcError::invalid("title is limited to 200 characters"));
        }
        let model = optional_string(params, "model")?.map(str::to_owned);
        if matches!(&model,Some(s) if s.trim().is_empty() || s.len()>256) {
            return Err(RpcError::invalid("model must contain 1-256 bytes"));
        }
        let cwd = optional_string(params, "cwd")?
            .filter(|s| !s.is_empty())
            .map(|s| {
                let path = fs::canonicalize(s)
                    .map_err(|e| RpcError::invalid(format!("cwd cannot be opened: {e}")))?;
                if !path.is_dir() {
                    return Err(RpcError::invalid("cwd must be an existing directory"));
                }
                Ok(path)
            })
            .transpose()?;
        let source = creation::canonical_source(optional_string(params, "source")?.unwrap_or("gui"));
        if peer.member.is_some() && !matches!(source, "gui" | "cli" | "tui") {
            return Err(teams::denied());
        }
        if source.len() > 64 {
            return Err(RpcError::invalid("source is limited to 64 bytes"));
        }
        if source == "channel" {
            return Err(RpcError::invalid("Channel sessions are created by the messaging gateway"));
        }
        let key = optional_string(params, "request_id")?
            .or(optional_string(params, "idempotency_key")?)
            .map(str::to_owned);
        if key.as_deref().is_some_and(|id| id.starts_with("channel-session-")) {
            return Err(RpcError::invalid("Request identity is reserved by the messaging gateway"));
        }
        if matches!(&key,Some(k) if k.is_empty() || k.len()>256) {
            return Err(RpcError::invalid(
                "request identity must contain 1-256 bytes",
            ));
        }
        if source == TELEGRAM_SOURCE || key.as_deref().is_some_and(|key| key.starts_with(TELEGRAM_ROUTE_PREFIX)) {
            return Err(RpcError::invalid("Telegram route identities are owned by the connector"));
        }
        let project = optional_string(params, "project_id")?;
        let key = peer.member.zip(key.as_deref()).map_or(key.clone(), |(actor, key)| {
            Some(format!("teams:{}:{key}", actor.member()))
        });
        let mut options: GenerationOptions = match params.get("generation_options") {
            Some(value) => serde_json::from_value(value.clone()).map_err(|e| RpcError::invalid(e.to_string()))?,
            None => GenerationOptions::default(),
        };
        if let Some(effort) = optional_string(params, "reasoning_effort")? { options.reasoning_effort = Some(effort.into()); }
        if let Some(group) = &provider.group { options.provider_group = Some(group.clone()); }
        options.validate().map_err(|e| RpcError::invalid(e.to_string()))?;
        if provider.config.kind == mercury_engine::ProviderKind::CliProxyApi {
            let mut config = provider.config.clone();
            if let Some(model) = &model {
                config.model.clone_from(model);
            } else if config.model.is_empty() {
                config.model = "catalog-selection".into();
            }
            config.validate_model_route(options.provider_group.as_deref())
                .map_err(|error| RpcError::invalid(error.to_string()))?;
            if provider.endpoint.is_none() && (!provider_name.is_empty() || options.provider_group.is_some()) {
                provider.endpoint = Some(provider_catalog::ModelEndpoint::new(None, &config).map_err(RpcError::internal)?);
            }
        } else if options.provider_group.is_some() {
            return Err(RpcError::invalid("Provider groups require CLIProxyAPI"));
        }
        // A profile-default client chat resolves the profile route on open. Persisting a
        // named endpoint or an unbound group would pin the old profile choice.
        if follow {
            provider.endpoint = None;
            provider.group = None;
            options.provider_group = None;
        }
        let mut creation = json!({"title":title,"model":model,"cwd":cwd,"source":source});
        if let Some(endpoint) = &provider.endpoint { creation["provider"] = json!(endpoint); }
        if let Some(project) = project { creation["project_id"] = json!(project); }
        if params.get("generation_options").is_some() || params.get("reasoning_effort").is_some() || provider.group.is_some() {
            creation["generation_options"] = json!(options);
        }
        if hidden { creation["hidden"] = json!(true); }
        let fingerprint = creation.to_string();
        // One admission lock covers durable lookup and creation, including reconnect retries.
        let mut creates = self.creates.lock().await;
        let replay = match &key {
            Some(key) => catalog::existing_creation(&creates, &self.library, key, &fingerprint)?,
            None => None,
        };
        let mut resolved_model = None;
        let id = if let Some(receipt) = &replay {
            receipt.session.clone()
        } else {
            if !Self::has_session_capacity(&mut *self.sessions.lock().await) {
                return Err(RpcError::new(
                    4001,
                    "session_limit",
                    "Close an idle session before creating another",
                ));
            }
            let model = model.or_else(|| provider.endpoint.as_ref().map(|_| provider.config.model));
            resolved_model = model.clone();
            let mut prepared = Settings {
                source: source.into(), channel_route: None, model, model_endpoint: provider.endpoint, cwd, cwd_explicit: false, cols: None, creation_key: key.clone(),
                creation_fingerprint: Some(fingerprint.clone()),
                creation_model: key.as_ref().and(resolved_model.clone()),
                metadata_revision: 0,
                execution_generation: 0, generation_options: options, memory_binding: None, governed_memory: None, shell_policy: None,
            };
            let default_project = if project.is_none() && peer.member.is_none() {
                self.library.default_project().map_err(RpcError::internal)?
            } else {
                None
            };
            let project = project.or_else(|| default_project.as_ref().map(|project| project.id.as_str()));
            prepared.cwd_explicit = self.pins_project_folder(peer, project, prepared.cwd.as_deref()).await?;
            let selected_memory = if peer.member.is_none() {
                Some(self.refresh_memory().await.map_err(RpcError::internal)?)
            } else {
                None
            };
            let local_backend = (peer.local_native && matches!(source, "cli" | "tui" | "gui"))
                .then(|| shell_exec::backend(self.library.root()));
            let summary = self.member_create_publication(peer.member, project, || {
                self.library.create_client_session(project, title, key.as_deref(), hidden, |summary, project_workspace| {
                if summary.directory.join("gateway.json").exists() {
                    let existing = Settings::read(&summary.directory)?;
                    if let Some(conflict) = catalog::commit_conflict(&existing, &prepared) {
                        return Err(anyhow::Error::new(conflict));
                    }
                } else {
                    if prepared.accepts_profile_memory() && let Some(memory) = &selected_memory {
                        prepared.memory_binding = memory.binding(summary)?;
                    }
                    if let Some(backend) = local_backend {
                        let cwd = prepared.cwd.as_deref().filter(|_| prepared.cwd_explicit)
                            .or(project_workspace)
                            .or(prepared.cwd.as_deref())
                            .map(Path::to_owned)
                            .unwrap_or_else(|| summary.directory.join("workspace"));
                        prepared.shell_policy = Some(shell_exec::Policy { cwd, backend });
                    }
                    prepared.save(&summary.directory)?;
                }
                Ok(())
            }).map_err(catalog::creation_error) })?;
            summary.id
        };
        if let Some(key) = key {
            let receipt = replay.unwrap_or(catalog::CreationReceipt {
                fingerprint,
                model: resolved_model,
                session: id.clone(),
            });
            if creates.len() >= 1024 {
                creates.clear();
            }
            // A replay keeps the evidence it was judged on; only a new creation
            // records the request that made it.
            creates.entry(key).or_insert(receipt);
        }
        let session = self.session(&id).await?;
        // Keep registry membership through the first subscription. A concurrent
        // catalog eviction must not leave a new lane on an orphaned Arc.
        let sessions = self.sessions.lock().await;
        if !sessions.get(&id).is_some_and(|live| Arc::ptr_eq(live, &session)) {
            return Err(RpcError::new(4004, "not_found", "The conversation was removed while opening it"));
        }
        if let Some(actor) = peer.member {
            let summary = lock(&session.summary).clone();
            self.authorize_member_session(&actor, &summary, &["view_session"])?;
        }
        peer.subscribe(&session, &id);
        let snapshot = self.snapshot(&session, peer, false);
        drop(sessions);
        Ok(snapshot)
    }

    /// `session.branch` (and `session.branch_whole` with `omit_messages`):
    /// fork a live session into a stored child that shares the parent's
    /// transcript so far. The result is the child's snapshot plus the
    /// upstream `title` and `parent` (the source session id) fields.
    async fn branch(self: &Arc<Self>, params: &Value, peer: &Peer, omit_messages: bool) -> RpcResult {
        let _keyed = if params["idempotency_key"].is_string() {
            Some(self.creates.lock().await)
        } else {
            None
        };
        self.branch_with_status(params, peer, omit_messages).await.map(|(reply, _)| reply)
    }

    async fn branch_with_status(
        self: &Arc<Self>, params: &Value, peer: &Peer, omit_messages: bool,
    ) -> std::result::Result<(Value, bool), RpcError> {
        let source_id = required_string(params, "session_id")?;
        let name = optional_string(params, "name")?.filter(|s| !s.trim().is_empty());
        if name.is_some_and(|name| name.chars().count() > 200) {
            return Err(RpcError::invalid("name is limited to 200 characters"));
        }
        // Upstream counts visible history rows; Mercury's transcript unit is
        // the turn, so `count` keeps the first `count` turns. A count of 0
        // copies the whole history, exactly as upstream treats it.
        let count = if omit_messages {
            None
        } else {
            match params.get("count") {
                None | Some(Value::Null) => None,
                Some(value) => Some(
                    value
                        .as_u64()
                        .ok_or_else(|| RpcError::invalid("count must be a positive integer"))?,
                ),
            }
        };
        let key = optional_string(params, "idempotency_key")?.map(str::to_owned);
        if matches!(&key, Some(k) if k.is_empty() || k.len() > 256) {
            return Err(RpcError::invalid(
                "request identity must contain 1-256 bytes",
            ));
        }
        let source = self.resolve(params).await?;
        if let Some(actor) = peer.member {
            let summary = lock(&source.summary).clone();
            self.authorize_member_session(&actor, &summary, &["view_session"])?;
        }
        if lock(&source.view).history.turns.is_empty() {
            return Err(RpcError::new(
                4008,
                "nothing_to_branch",
                "nothing to branch — send a message first",
            ));
        }
        if !Self::has_session_capacity(&mut *self.sessions.lock().await) {
            return Err(RpcError::new(
                4001,
                "session_limit",
                "Close an idle session before creating another",
            ));
        }
        let key = peer.member.zip(key.as_deref()).map_or(key.clone(), |(actor, key)| {
            Some(format!("teams:{}:{key}", actor.member()))
        });
        let (summary, created) = self
            .library
            .branch_session_keyed_with_status(
                source_id,
                name,
                count.map(|count| count as usize),
                key.as_deref(),
            )
            .map_err(RpcError::branch)?;
        if !summary.directory.join("gateway.json").exists() {
            // The child inherits the parent's route and workspace; its
            // creation identity and memory binding stay its own.
            let mut settings = lock(&source.settings).clone();
            settings.creation_key = None;
            settings.creation_fingerprint = None;
            settings.creation_model = None;
            settings.memory_binding = None;
            settings.governed_memory = None;
            settings.metadata_revision = 0;
            settings.execution_generation = 0;
            settings.save(&summary.directory).map_err(RpcError::internal)?;
        }
        let session = self.session(&summary.id).await?;
        // Keep registry membership through the first subscription, as create does.
        let sessions = self.sessions.lock().await;
        if !sessions.get(&summary.id).is_some_and(|live| Arc::ptr_eq(live, &session)) {
            return Err(RpcError::new(4004, "not_found", "The conversation was removed while opening it"));
        }
        if let Some(actor) = peer.member {
            let child = lock(&session.summary).clone();
            self.authorize_member_session(&actor, &child, &["view_session"])?;
        }
        peer.subscribe(&session, &summary.id);
        let mut result = self.snapshot(&session, peer, omit_messages);
        drop(sessions);
        result["title"] = json!(summary.title);
        result["parent"] = json!(source_id);
        Ok((result, created))
    }

    async fn list(self: &Arc<Self>, params: &Value, peer: &Peer, active: bool) -> RpcResult {
        let limit = params["limit"].as_u64().unwrap_or(200).min(1000) as usize;
        let title = optional_string(params, "title")?;
        let query = optional_string(params, "query")?.map(str::to_lowercase);
        let workspace = optional_string(params, "workspace")?.map(PathBuf::from);
        let scope = optional_string(params, "scope")?.unwrap_or(if peer.canonical {
            "live"
        } else {
            "stored"
        });
        if !matches!(scope, "live" | "stored") {
            return Err(RpcError::invalid("scope must be live or stored"));
        }
        let archive = match optional_string(params, "archive")? {
            None | Some("active") => mercury_library::ArchiveFilter::Active,
            Some("archived") => mercury_library::ArchiveFilter::Archived,
            Some("all") => mercury_library::ArchiveFilter::All,
            Some(_) => return Err(RpcError::invalid("archive must be active, archived, or all")),
        };
        let filter = ListFilter {
            title: title.map(str::to_owned),
            query,
            workspace,
            archive,
            include_hidden: params["include_hidden"].as_bool().unwrap_or(false),
            live_only: active || (peer.canonical && scope == "live"),
            canonical: peer.canonical,
            compact: active && !peer.canonical,
            scoped_sessions: peer.principal.as_ref().and_then(|p| p.grant.as_ref()).map(|g| g.sessions.clone()),
        };
        let page = if filter.canonical && !filter.live_only {
            let member = peer.member.as_ref().map(|actor| (actor.profile(), actor.member()));
            let view = (transcript_page::profile_key(&self.library), member, peer.grant(),
                &filter.title, &filter.query, &filter.workspace, filter.archive, filter.include_hidden);
            Some(session_listing::StoredPage::new(view, optional_string(params, "cursor")?)
                .map_err(RpcError::invalid)?)
        } else {
            if params["cursor"].is_string() {
                return Err(RpcError::unsupported("Cursors require a native stored session list"));
            }
            None
        };
        // Snapshot the live table so disk reads never hold the gateway-wide session lock.
        let sessions: HashMap<String, Arc<LiveSession>> = self.sessions.lock().await.clone();
        let shared = Arc::clone(self);
        let member = peer.member;
        let session_listing::Page { rows, next_cursor } = tokio::task::spawn_blocking(move || {
            let catalog = shared.library.catalog_snapshot()?;
            let chats = catalog.list_sessions(&mercury_library::SessionQuery {
                archive: filter.archive,
                include_hidden: filter.include_hidden,
                ..Default::default()
            })?;
            session_listing::select(chats, limit, page, |summary| {
                shared.list_row(&sessions, &filter, member.as_ref(), &catalog, summary)
            })
        })
        .await.map_err(RpcError::internal)?
        .map_err(RpcError::internal)?
        .ok_or_else(|| RpcError::invalid("Session list changed. Restart the listing"))?;
        if peer.canonical {
            Ok(json!({"sessions":rows,"scope":scope,"profile_name":self.profile_name,
                "next_cursor":next_cursor,"project_scope_available":true,"audience_available":true}))
        } else {
            Ok(json!({"sessions":rows}))
        }
    }

    /// One unreadable conversation is left out rather than hiding every other row.
    fn list_row(
        &self,
        sessions: &HashMap<String, Arc<LiveSession>>,
        filter: &ListFilter,
        member: Option<&teams::PolicyActor>,
        catalog: &mercury_library::CatalogSnapshot,
        summary: &SessionSummary,
    ) -> Result<Option<Value>> {
        if filter.scoped_sessions.as_ref().is_some_and(|ids| !ids.contains(&summary.id)) { return Ok(None); }
        if member.is_some_and(|actor| !self.member_views_session(actor, summary)) {
            return Ok(None);
        }
        if filter.live_only && !sessions.contains_key(&summary.id) {
            return Ok(None);
        }
        if filter.title.as_ref().is_some_and(|t| t != &summary.title) {
            return Ok(None);
        }
        if filter.query.as_ref().is_some_and(|q| {
            !summary.title.to_lowercase().contains(q) && !summary.id.contains(q)
        }) {
            return Ok(None);
        }
        let Ok(settings) = Settings::read(&summary.directory) else {
            eprintln!("Skipped conversation {} with unreadable gateway settings", summary.id);
            return Ok(None);
        };
        let cwd = match summary.project_id.as_deref() {
            Some(id) => Some(catalog.projects().iter().find(|p| p.id == id)
                .context("Workspace does not exist in this library")?.path.clone()),
            None => settings.cwd,
        };
        if filter.workspace.as_ref().is_some_and(|w| cwd.as_ref().is_none_or(|c| !c.starts_with(w))) {
            return Ok(None);
        }
        if filter.scoped_sessions.is_some() {
            return Ok(Some(json!({"id":summary.id,"session_id":summary.id,"title":summary.title,"archived":summary.archived})));
        }
        let (history, running, authority) = if let Some(session) = sessions.get(&summary.id) {
            let view = lock(&session.view);
            (view.history.clone(), view.running, Some(view.authority.clone()))
        } else {
            match read_record(&summary.directory) {
                Ok(record) => (record.history, false, record.authority),
                Err(_) => {
                    eprintln!("Skipped conversation {} with an unreadable transcript", summary.id);
                    return Ok(None);
                }
            }
        };
        let message_count = message_count(&history);
        let model = settings
            .model
            .unwrap_or_else(|| self.provider().model.clone());
        let preview = history
            .turns
            .first()
            .map(|t| shorten(&t.prompt, 160))
            .unwrap_or_default();
        let last_reply = visible_last_reply(&history, authority.as_ref());
        if filter.compact {
            Ok(Some(json!({"current":false,"id":summary.id,"last_active":epoch_time(&summary.updated_at),
                "message_count":message_count,"model":model,"preview":preview,"session_key":summary.id,
                "source":settings.source,"started_at":epoch_time(&summary.created_at),"status":if running {"running"} else {"idle"},"title":summary.title})))
        } else {
            let mut row = json!({"id":summary.id,"title":summary.title,"preview":preview,"started_at":epoch_time(&summary.created_at),"message_count":message_count,"source":settings.source,"archived":summary.archived,"hidden":summary.hidden,"pinned":summary.pinned});
            if filter.canonical {
                row["session_id"] = json!(summary.id);
                row["project_id"] = json!(summary.project_id);
                row["audience"] = self.session_audience(summary);
                row["roster_audience"] = json!(summary.roster_audience);
                if let Some(actor) = member {
                    row["scope_id"] = json!(self.member_session_scope(actor.profile(), summary).ok());
                }
                row["running"] = json!(running);
                row["model"] = json!(model);
                row["last_reply"] = json!(last_reply);
                row["cwd"] = json!(cwd);
                row["workspace"] = row["cwd"].clone();
                // Conversation activity, as the library orders chats: a rename or a pin changes
                // `updated_at` but is not activity.
                row["last_active_at"] = json!(epoch_time(summary.recency()));
            }
            Ok(Some(row))
        }
    }

    fn can_view_replay_approvals(&self, peer: &Peer, summary: &SessionSummary) -> bool {
        peer.member.is_none_or(|actor| {
            self.authorize_member_session(&actor, summary, &["view_approvals"]).is_ok()
        })
    }
    async fn events_stats(&self) -> RpcResult {
        // Stock ``event_replay.replay_stats``: process-wide replay-buffer
        // occupancy. Mercury has no separate process cap; the process bound
        // is the per-session cap times the session cap.
        let sessions: Vec<_> = self.sessions.lock().await.values().cloned().collect();
        let (mut counted, mut events, mut bytes) = (0usize, 0usize, 0usize);
        for session in &sessions {
            let view = lock(&session.view);
            if view.sequence > 0 {
                counted += 1;
            }
            events += view.replay.len();
            bytes += view.replay_bytes;
        }
        Ok(json!({"sessions":counted,"events":events,"bytes":bytes,
            "max_per_session":MAX_REPLAY_EVENTS,"max_bytes_per_session":MAX_REPLAY_BYTES,
            "max_bytes_process":MAX_SESSIONS * MAX_REPLAY_BYTES}))
    }

    async fn replay(&self, params: &Value, peer: &Peer) -> RpcResult {
        // Like the upstream shared client, reconnect replay can precede resume.
        let session = self.resolve(params).await?;
        let id = lock(&session.summary).id.clone();
        let cursor = params["last_sequence"]
            .as_u64()
            .or_else(|| params["last_seen"].as_u64())
            .unwrap_or(0);
        let cursor_epoch = optional_string(params, "replay_epoch")?;
        let summary = lock(&session.summary).clone();
        let can_view_requests = self.can_view_replay_approvals(peer, &summary);
        let view = lock(&session.view);
        let truncated = view.replay_requires_snapshot(cursor, cursor_epoch);
        let events = if truncated {
            Vec::new()
        } else {
            view.replay_after(cursor)
                .map(|event| project_event(&visible_replay_event(event, can_view_requests), peer.scoped()))
                .collect::<Vec<_>>()
        };
        // A later resume can bridge events published beyond this reply's cutoff.
        if !peer.events.is_live(&id) {
            peer.events.remember_replay(
                &id,
                socket_events::ReplayPosition {
                    epoch: view.replay_epoch.clone(),
                    sequence: view.sequence,
                    snapshot_required: truncated,
                },
            );
        }
        Ok(
            json!({"count":events.len(),"events":events,"latest_seq":view.sequence,"last_sequence":view.sequence,
            "truncated":truncated,"snapshot_required":truncated,"epoch":self.epoch,"replay_epoch":view.replay_epoch,"open_requests":[]}),
        )
    }

    async fn interrupt(self: &Arc<Self>, params: &Value, peer: &Peer, admission: bool) -> RpcResult {
        let session = self.attached(params, peer).await?;
        let summary = lock(&session.summary).clone();
        let id = summary.id.clone();
        let action = if admission { "cancel_turn" } else { "interrupt_turn" };
        let mut view = lock(&session.view);
        peer.check_native_route(&view)?;
        let mut requested = None;
        if admission {
            let admission_id = required_string(params, "admission_id")?;
            requested = Some(admission_id.to_owned());
            let receipt = view.authority
                .receipts
                .iter()
                .find(|r| r.id == admission_id)
                .cloned()
                .ok_or_else(|| RpcError::new(4004, "not_found", "Admission is not retained"))?;
            receipt.check_controller(peer)?;
            if receipt.status == "terminal" {
                return Ok(receipt.value(&self.profile_id, &id, self.authority_epoch, false));
            }
            if matches!(receipt.status.as_str(), "queued" | "parked") {
                let mut next = view.authority.clone();
                let pending = next.receipts.iter_mut().find(|r| r.id == admission_id).expect("found admission");
                pending.status = "terminal".into();
                pending.outcome = Some("cancelled".into());
                let result = pending.value(&self.profile_id, &id, self.authority_epoch, false);
                let round = pending.group.as_ref().map(|group| group.round.clone());
                let open_round = view.open_group_round(round.as_deref());
                let occurrence = pending.loop_occurrence.clone();
                if let Some(round) = &round { next.cancel_group(round); }
                if let Some(occurrence) = occurrence
                    && let Some(state) = next.session_loop.as_mut()
                {
                    state.settle(&occurrence, "cancelled", "", None, chrono::Utc::now().timestamp_millis());
                }
                self.member_session_publication(peer.member, &summary, &[action], || {
                    next.persist(&session.writer, None).map_err(RpcError::internal)
                })?;
                view.authority = next;
                view.clear_claim_failure_for(admission_id);
                view.revision += 1;
                self.emit_group_round_settlement_locked(&session, &id, &mut view, open_round);
                drop(view);
                self.scheduler_notify.notify_one();
                self.emit(&session,"session.info",self.info(&session));
                if let Err(error) = self.start_next_for(session.clone(), Some(peer)) {
                    self.emit(&session,"error",json!({"message":error.to_string()}));
                }
                return Ok(result);
            }
            // A member the running claim started answers for that one execution: a
            // cancel addressed to it stops the turn and reports this member's receipt.
            if !Self::answers_for_active_turn(&view, &receipt) {
                return Err(RpcError::new(
                    4001,
                    "admission_started",
                    "The requested admission is not the active turn",
                ));
            }
        } else if peer.canonical {
            let generation = params["execution_generation"].as_u64().ok_or_else(|| {
                RpcError::invalid("execution_generation is required on native controls")
            })?;
            if generation != view.generation {
                return Err(RpcError::fenced(
                    "stale_generation",
                    "This control refers to an older turn",
                    &view,
                ));
            }
        }
        let interrupted = view.running;
        if interrupted && !admission {
            Self::check_active_controller(&view, peer)?;
            // A session interrupt also parks queued work; a scoped actor may not
            // park a different actor's admissions as a side effect.
            for queued in view.authority.receipts.iter().filter(|r| r.status == "queued") {
                queued.check_controller(peer)?;
            }
        }
        self.member_session_publication(peer.member, &summary, &[action], || {
            Self::stop_active_turn(&session, &mut view, !admission)
        })?;
        if admission {
            // The requested member answers for itself, whether it headed the claimed
            // snapshot or followed it in the same execution.
            let requested = requested.as_deref().expect("the admission branch names the receipt");
            let receipt = view.authority
                .receipts
                .iter()
                .find(|r| r.id == requested)
                .expect("the requested admission is retained");
            return Ok(receipt.value(&self.profile_id, &id, self.authority_epoch, false));
        }
        if peer.canonical {
            Ok(
                json!({"ref":{"profile_id":self.profile_id,"session_id":id},"instance_id":self.instance_id,"authority_epoch":self.authority_epoch,
                "revision":view.revision,"execution_generation":view.generation,"execution_state":if view.running {"running"} else {"idle"}}),
            )
        } else {
            Ok(
                json!({"status":if interrupted {"interrupted"} else {"not_interrupted"},"interrupted":interrupted}),
            )
        }
    }

    /// Whether `receipt` is the receipt the running turn answers for: the claimed head,
    /// or a member that same claim started. Independent, later input is neither, so it
    /// keeps waiting for the next claim.
    fn answers_for_active_turn(view: &View, receipt: &Receipt) -> bool {
        let Some(active) = view.current_admission.as_ref() else {
            return false;
        };
        if &receipt.id == active {
            return true;
        }
        matches!(receipt.status.as_str(), "started" | "unknown")
            && view
                .authority
                .receipts
                .iter()
                .any(|row| &row.id == active && row.same_execution(receipt))
    }

    async fn respond(&self, params: &Value, peer: &Peer) -> RpcResult {
        let session = self.attached(params, peer).await?;
        let _settlement = self.admitted_operations.token();
        let choice = optional_string(params, "choice")?.unwrap_or("deny");
        if !matches!(choice, "once" | "deny") {
            return Err(RpcError::invalid(
                "Only the offered once and deny choices are supported",
            ));
        }
        let requested =
            optional_string(params, "prompt_id")?.or(optional_string(params, "request_id")?);
        if peer.canonical && requested.is_none() {
            return Err(RpcError::invalid("prompt_id is required"));
        }
        let all = params["all"].as_bool() == Some(true);
        let session_id = lock(&session.summary).id.clone();
        let settler = peer.effect_actor();
        let mut resolved = 0;
        let mut identity = Vec::new();
        {
            let settings = lock(&session.settings);
            let mut view = lock(&session.view);
            peer.check_native_route(&view)?;
            if peer.canonical {
                let generation = params["execution_generation"]
                    .as_u64()
                    .ok_or_else(|| RpcError::invalid("execution_generation is required"))?;
                // A draft review belongs to the chat, not a turn: it is fenced by the
                // generation it was opened at, so a turn started meanwhile does not strand it.
                let fence = requested
                    .filter(|_| !all)
                    .and_then(|id| view.approvals.get(id))
                    .filter(|approval| matches!(approval.action, ApprovalAction::Identity { .. }))
                    .and_then(|approval| approval.payload["execution_generation"].as_u64())
                    .unwrap_or(view.generation);
                if generation != fence {
                    return Err(RpcError::fenced(
                        "stale_generation",
                        "This approval belongs to an older turn",
                        &view,
                    ));
                }
            }
            let ids: Vec<_> = if all {
                live_tool_approvals(&view.approvals).map(|(id, _)| id.clone()).collect()
            } else if let Some(id) = requested {
                vec![id.to_owned()]
            } else {
                // "The pending approval" means this actor's live tool approval; a draft
                // review and another actor's request are answered only by id.
                live_tool_approvals(&view.approvals)
                    .find(|(_, approval)| approval.identity.as_ref().is_some_and(|identity| {
                        self.check_prompt_identity(&session_id, &view, settings.cwd.as_deref(), identity, &settler).is_ok()
                    }))
                    .map(|(id, _)| id.clone()).into_iter().collect()
            };
            for id in ids {
                if self.answer_tool_approval(
                    &session, &session_id, &mut view, settings.cwd.as_deref(),
                    &id, choice == "once", &settler, || Ok(()),
                )? {
                    resolved += 1;
                    continue;
                }
                let can_review = view.approvals.get(&id).is_some_and(|approval| {
                    matches!(&approval.action, ApprovalAction::Identity { peer: actor, .. }
                        if actor == &peer.id && requested == Some(id.as_str()) && peer.local_native
                            && approval.expires_ms > chrono::Utc::now().timestamp_millis())
                });
                if can_review
                    && let Some(Approval { action: ApprovalAction::Identity { apply, .. }, timeout, .. }) =
                        view.approvals.remove(&id)
                {
                    timeout.cancel();
                    if choice == "once" {
                        identity.push((id, apply));
                    } else {
                        resolved += 1;
                        self.emit_scoped_locked(
                            &session, &session_id, &mut view, "approval.settled",
                            json!({"prompt_id":id,"request_id":id,"status":"resolved"}),
                            EventScope::Session,
                        );
                    }
                }
            }
        }
        let mut identity_failed = false;
        for (id, apply) in identity {
            let settlement = self.admitted_operations.token();
            let apply = tokio::task::spawn_blocking(move || {
                let _settlement = settlement;
                apply()
            });
            let status = if apply.await.is_ok_and(|result| result.is_ok()) {
                resolved += 1;
                "resolved"
            } else {
                identity_failed = true;
                "failed"
            };
            self.emit_scoped_locked(
                &session, &session_id, &mut lock(&session.view), "approval.settled",
                json!({"prompt_id":id,"request_id":id,"status":status}),
                EventScope::Session,
            );
        }
        if identity_failed {
            return Err(RpcError::new(4001, "ego_identity_stale", "The Identity draft could not be saved. Review it again."));
        }
        if peer.canonical && resolved == 0 {
            return Err(RpcError::new(
                4001,
                "prompt_stale",
                "Approval is no longer waiting; resume to refresh",
            ));
        }
        if peer.canonical {
            Ok(json!({"status":"resolved"}))
        } else {
            Ok(json!({"resolved":resolved}))
        }
    }

    async fn mutate(&self, params: &Value, peer: &Peer, canonical_method: bool) -> RpcResult {
        let operation = if canonical_method {
            required_string(params, "operation")?
        } else {
            "rename"
        };
        if operation == "rewind" {
            let session = self.attached(params, peer).await?;
            return self.rewind_committed(&session, params, peer).await;
        }
        let session = self.attached(params, peer).await?;
        if !matches!(operation, "rename" | "model") {
            return Err(RpcError::unsupported(format!(
                "session.mutate operation {operation} is not implemented"
            )));
        }
        let payload = if canonical_method {
            &params["payload"]
        } else {
            params
        };
        if !payload.is_object() {
            return Err(RpcError::invalid("payload must be an object"));
        }
        let request_id = if canonical_method {
            Some(required_string(params, "request_id")?)
        } else {
            None
        };
        if request_id.is_some_and(|s| s.is_empty() || s.len() > 256) {
            return Err(RpcError::invalid("request_id must contain 1-256 bytes"));
        }
        let fingerprint=json!({"operation":operation,"payload":payload,"expected_revision":params["expected_revision"],"expected_generation":params["expected_generation"]}).to_string();
        let _admissions = lock(&self.admissions);
        self.require_admission()?;
        // The lock order is shared with info(): summary, settings, config, view.
        let mut summary = lock(&session.summary);
        let mut settings = lock(&session.settings);
        let mut config = lock(&session.config);
        let mut view = lock(&session.view);
        let id = summary.id.clone();
        if let Some(request_id) = request_id {
            if let Some((_, old, value)) =
                view.mutations.iter().find(|(key, _, _)| key == request_id)
            {
                if old != &fingerprint {
                    return Err(RpcError::new(
                        4001,
                        "request_conflict",
                        "Mutation request identity was reused with different options",
                    ));
                }
                return Ok(value.clone());
            }
            let expected = params["expected_revision"]
                .as_u64()
                .ok_or_else(|| RpcError::invalid("expected_revision is required"))?;
            if expected != view.revision {
                return Err(RpcError::fenced(
                    "revision_conflict",
                    "Session changed; resume before editing",
                    &view,
                ));
            }
        }
        let action = if operation == "model" { "set_session_model" } else { "rename_session" };
        let authorized_summary = summary.clone();
        self.member_session_publication(peer.member, &authorized_summary, &[action], || {
            if operation == "model" {
                if view.running {
                    return Err(RpcError::fenced(
                        "session_busy",
                        "Change the model after the turn finishes",
                        &view,
                    ));
                }
                let expected = params["expected_generation"]
                    .as_u64()
                    .ok_or_else(|| RpcError::invalid("expected_generation is required"))?;
                if expected != view.generation {
                    return Err(RpcError::fenced(
                        "stale_generation",
                        "Session execution changed",
                        &view,
                    ));
                }
                let provider_name = optional_string(payload, "provider")?;
                if peer.member.is_some() && provider_name.is_some_and(|name| {
                    !matches!(name, "" | "current") && name != provider_label(&self.provider())
                }) {
                    return Err(RpcError::unsupported("Only the gateway’s configured provider is available"));
                }
                let selected = provider_name.map(|provider| {
                    self.select_model_provider(provider, peer.local_native)
                }).transpose()?;
                reject_options(payload, &["reasoning", "confirm"])?;
                let model = required_string(payload, "model")?;
                if model.trim().is_empty() || model.len() > 256 {
                    return Err(RpcError::invalid("model must contain 1-256 bytes"));
                }
                let mut saved = settings.clone();
                if config.model != model {
                    saved.generation_options.provider_group = None;
                }
                if let Some(route) = &selected {
                    saved.model_endpoint.clone_from(&route.endpoint);
                    saved.generation_options.provider_group.clone_from(&route.group);
                }
                saved.model = Some(model.into());
                if let Some(value) = payload.get("generation_options") {
                    saved.generation_options = serde_json::from_value(value.clone()).map_err(|e| RpcError::invalid(e.to_string()))?;
                    saved.generation_options.validate().map_err(|e| RpcError::invalid(e.to_string()))?;
                }
                if let Some(group) = selected.as_ref().and_then(|route| route.group.as_ref()) {
                    saved.generation_options.provider_group = Some(group.clone());
                }
                let target = selected.as_ref().map_or(&*config, |route| &route.config);
                let group = saved.generation_options.provider_group.as_deref();
                if peer.member.is_some() && group != settings.generation_options.provider_group.as_deref() && group.is_some() {
                    return Err(RpcError::unsupported("Provider group changes require the private profile client"));
                }
                if target.kind == mercury_engine::ProviderKind::CliProxyApi {
                    let mut target = target.clone();
                    target.model = model.into();
                    target.validate_model_route(group)
                        .map_err(|error| RpcError::invalid(error.to_string()))?;
                    if saved.model_endpoint.is_none()
                        && (provider_name.is_some_and(|name| !name.is_empty()) || group.is_some())
                    {
                        saved.model_endpoint = Some(provider_catalog::ModelEndpoint::new(None, &target).map_err(RpcError::internal)?);
                    }
                } else if group.is_some() {
                    return Err(RpcError::invalid("Provider groups require CLIProxyAPI"));
                }
                if saved.model_endpoint != settings.model_endpoint
                    && view.authority.receipts.iter().any(|receipt| receipt.status != "terminal")
                {
                    return Err(RpcError::fenced("session_busy", "Settle queued turns before changing providers", &view));
                }
                let changed = saved.model_endpoint != settings.model_endpoint
                    || saved.generation_options.native_route() != settings.generation_options.native_route()
                    || saved.generation_options.provider_group != settings.generation_options.provider_group
                    || config.model != model
                    || selected.as_ref().is_some_and(|route| route.config != *config);
                saved.metadata_revision += 1;
                saved.save(&session.dir).map_err(RpcError::internal)?;
                *settings = saved;
                if changed { let _ = mercury_engine::discard_prepared_summary(&session.dir); }
                if let Some(route) = selected { *config = route.config; }
                config.model = model.into();
            } else {
                let title = required_string(payload, "title")?;
                if title.trim().is_empty() || title.chars().count() > 200 {
                    return Err(RpcError::invalid("title must contain 1-200 characters"));
                }
                let mut saved = settings.clone();
                saved.metadata_revision += 1;
                if saved.model_endpoint.is_none() && saved.generation_options.provider_group.is_some() {
                    // An unbound chat can inherit a group on reopen. Keep its stored choice on rename.
                    saved.generation_options.provider_group =
                        Settings::read(&session.dir).map_err(RpcError::internal)?.generation_options.provider_group;
                }
                saved.save(&session.dir).map_err(RpcError::internal)?;
                settings.metadata_revision = saved.metadata_revision;
                *summary = self
                    .library
                    .rename_session(&id, title)
                    .map_err(RpcError::internal)?;
            }
            Ok(())
        })?;
        view.revision += 1;
        let receipt = json!({"session_id":id,"operation":operation,"revision":view.revision,"execution_generation":view.generation,"ok":true});
        if let Some(request_id) = request_id {
            view.mutations
                .push_back((request_id.into(), fingerprint, receipt.clone()));
            while view.mutations.len() > 256 {
                view.mutations.pop_front();
            }
        }
        drop(view);
        drop(config);
        drop(settings);
        drop(summary);
        self.emit(&session, "session.updated", receipt.clone());
        self.emit(&session, "session.info", self.info(&session));
        Ok(receipt)
    }

    /// Move an idle session's working directory while preserving project membership.
    async fn set_session_cwd(&self, params: &Value, peer: &Peer) -> RpcResult {
        let raw = required_string(params, "cwd")?;
        let raw = raw.trim();
        if raw.is_empty() {
            return Err(RpcError::invalid("cwd required"));
        }
        let expanded = if raw == "~" {
            std::env::var_os("HOME").map(std::path::PathBuf::from)
        } else if let Some(rest) = raw.strip_prefix("~/") {
            std::env::var_os("HOME").map(|home| std::path::PathBuf::from(home).join(rest))
        } else {
            Some(std::path::PathBuf::from(raw))
        };
        let Some(candidate) = expanded else {
            return Err(RpcError::invalid("cwd home directory is not available"));
        };
        if !candidate.is_absolute() {
            return Err(RpcError::invalid("cwd must be an absolute path"));
        }
        let target = fs::canonicalize(&candidate)
            .map_err(|error| RpcError::invalid(format!("cwd cannot be opened: {error}")))?;
        if !target.is_dir() {
            return Err(RpcError::invalid("cwd must be an existing directory"));
        }
        let session = self.attached(params, peer).await?;
        self.require_admission()?;
        {
            let view = lock(&session.view);
            if view.running {
                return Err(RpcError::fenced(
                    "session_busy",
                    "Change the working directory after the turn finishes",
                    &view,
                ));
            }
        }
        session.change_workspace(&target, true, |_, saved| {
            saved.save(&session.dir)?;
            Ok(None)
        }).await?;
        let info = self.info(&session);
        self.emit(&session, "session.info", info.clone());
        Ok(info)
    }

    fn hold_hosted_turn_unknown(
        &self,
        session: &LiveSession,
        id: &str,
        view: &mut View,
        admission: &Receipt,
        cause: HostedTurnUncertainty,
    ) {
        if peer_routes::active_claim(view, admission).is_none() {
            return;
        }
        let (reason, message) = match cause {
            HostedTurnUncertainty::LeaseExpired => ("room_lease_expired", "The hosted room execution lease ended"),
            HostedTurnUncertainty::EffectUnconfirmed => ("hosted_effect_unconfirmed", "A dispatched tool has an unconfirmed outcome"),
        };
        let mut authority = view.authority.clone();
        authority.fence_execution_unknown(&admission.id, &json!({"status":"unknown","reason":reason,"unknown_execution":true}));
        authority.cancel_unavailable_hosted_queue(self.hosted_rooms);
        let failed = authority.persist(&session.writer, None).err();
        // A failed write leaves the started claim on disk. Recovery also marks it unknown.
        view.authority = authority;
        view.revision += 1;
        view.running = false;
        view.started = None;
        view.cancel = None;
        view.current_admission = None;
        view.corrections = None;
        view.correction_receipts.clear();
        if let Some(error) = failed {
            self.emit_locked(session, id, view, "error", json!({"message":format!("Could not save unknown room execution: {error:#}")}));
        }
        self.emit_locked(
            session, id, view, "message.complete",
            json!({"text":"","status":"unknown","error":message,"partial":true}),
        );
    }

    fn can_run_member(&self, admission: &Receipt, summary: &SessionSummary) -> bool {
        self.publish_member_turn(admission.member_turn.as_ref(), || ()).is_ok()
            && admission.group.as_ref().is_none_or(|member| {
                member.check_owner(&self.library, summary.bot.as_deref()).is_ok()
            })
    }

    async fn prepare_member(
        &self, session: &LiveSession, summary: &SessionSummary, engine: &Session,
        members: &mut HashMap<String, Session>, admission: &Receipt,
    ) -> Result<()> {
        let Some(member) = &admission.group else { return Ok(()) };
        member.check_owner(&self.library, summary.bot.as_deref())?;
        let profile = self.library.bot_profile(&member.name)?;
        if !members.contains_key(&member.name) {
            let handle = self.library.bot_session_profile(&member.name)?;
            let variant = engine.profile_variant(&handle, &summary.id)?;
            if let Some(controls) = variant.process_controls() {
                lock(&session.member_controls).insert(member.name.clone(), controls);
            }
            members.insert(member.name.clone(), variant);
        }
        let target = members.get_mut(&member.name).expect("prepared group member");
        target.set_image_plugin(self.image_plugin);
        target.set_plugin_runtime(self.plugin_runtime(&profile).await);
        target.set_plugin_tools(self.plugin_tools.clone());
        Ok(())
    }

    async fn run_turn(
        self: Arc<Self>,
        session: Arc<LiveSession>,
        mut config: Config,
        claim: Claim,
        cancel: CancellationToken,
    ) -> bool {
        let Claim { head: mut admission, members } = claim;
        let member_ids: Vec<String> = members.iter().map(|member| member.id.clone()).collect();
        let governed = self.governed_memory_selected().unwrap_or(true);
        let restricted = admission.member_turn.is_some() || governed;
        let _client_watch = admission.client_turn.as_ref().map(|scope| scope.watch(cancel.clone()));
        let summary = lock(&session.summary).clone();
        let id = summary.id.clone();
        if !self.can_run_member(&admission, &summary) {
            let mut view = lock(&session.view);
            let mut authority = view.authority.clone();
            let members = authority.member_indices(&member_ids);
            if !members.is_empty() {
                authority.park_members(&members);
                if let Some(group) = &admission.group {
                    authority.cancel_group(&group.round);
                }
                match authority.persist(&session.writer, None) {
                    Ok(()) => {
                        view.authority = authority;
                        view.revision += 1;
                    }
                    Err(error) => {
                        eprintln!("Could not park turn {}: {error:#}", admission.id);
                        self.emit_locked(&session, &id, &mut view, "error",
                            json!({"message":"Could not save parked turn"}));
                    }
                }
            }
            view.running = false;
            view.current_admission = None;
            view.cancel = None;
            view.started = None;
            view.corrections = None;
            drop(view);
            self.emit(&session, "session.info", self.info(&session));
            return false;
        }
        config.model.clone_from(&admission.model);
        let judge_config = admission.loop_occurrence.as_ref().map(|_| config.clone());
        let selected_memory = if restricted {
            profile_memory::Selected::default()
        } else {
            self.selected_memory_for(&summary).await
        };
        #[cfg(feature = "reliquary")]
        let governed_query = governed.then(|| governed_memory::turn_query(&self, &session, &admission)).flatten();
        #[cfg(feature = "reliquary")]
        let governed_revision = governed_query.as_ref().map(|(_, revision)| *revision);
        let hosted_lease_expires_at_ms = {
            let mut view = lock(&session.view);
            if peer_routes::active_claim(&view, &admission).is_none() {
                eprintln!("Cannot start stale turn {}", admission.id);
                return false;
            }
            if view.authority.route.check_hosted_execution(self.hosted_rooms).is_err() {
                self.hold_hosted_turn_unknown(&session, &id, &mut view, &admission, HostedTurnUncertainty::LeaseExpired);
                return false;
            }
            view.authority.route.hosted_room.as_ref().map(|lease| lease.expires_at_ms)
        };
        let deadline = hosted_lease_expires_at_ms.map(|expires_at_ms| {
            let millis = expires_at_ms.saturating_sub(chrono::Utc::now().timestamp_millis());
            tokio::time::Instant::now() + Duration::from_millis(millis.max(0) as u64)
        });
        let hosted = deadline.is_some();
        let deadline_elapsed = || deadline.is_some_and(|at| tokio::time::Instant::now() >= at);
        let timer_lifetime = CancellationToken::new();
        let _stop_timer = timer_lifetime.clone().drop_guard();
        if let Some(deadline) = deadline {
            let cancel = cancel.clone();
            self.gateway_tasks.spawn(async move {
                tokio::select! {
                    _ = timer_lifetime.cancelled() => {},
                    _ = tokio::time::sleep_until(deadline) => cancel.cancel(),
                }
            });
        }
        let controls = mercury_engine::TurnControls {
            client_mcp: admission.client_turn.as_ref().map(|s| s.tools.clone()).unwrap_or_default(),
            restricted,
            unattended: admission.unattended,
            corrections: lock(&session.view).corrections.as_ref().map(|(_, receiver)| receiver.clone()),
            clarify: run_projection::can_clarify(&admission, &session),
            volatile_history: hosted,
            hosted_lease_expires_at_ms,
            channel_tools: admission.channel.as_ref().is_some_and(|policy| policy.tools),
            model_route_pinned: admission.model_route_pinned.unwrap_or_else(|| {
                // Scheduled receipts from before fallback support keep their original route policy.
                admission.input_id.as_deref().is_some_and(|id| id.starts_with("cron:"))
                    && lock(&session.settings).source == "scheduled"
            }) || admission.channel.as_ref().is_some_and(|channel| channel.model_route_pinned),
            delegate_wire: None,
            channel_policy: admission.channel.as_ref().map(|channel| channel.policy.clone()).unwrap_or_default(),
            on_background_plan_limit: self.background_plan_limit(&session, hosted, restricted),
            on_approval_mode: Some(Box::new({
                let shared = self.clone();
                let session = session.clone();
                let admission_id = admission.id.clone();
                move |mode: &str| {
                    let mut view = lock(&session.view);
                    if !view.running || view.current_admission.as_deref() != Some(admission_id.as_str()) {
                        return;
                    }
                    view.turn_approval_mode = Some(mode.to_owned());
                    drop(view);
                    shared.emit(&session, "session.info", shared.info(&session));
                }
            })),
        };
        let feedback_stop = cancel.child_token();
        let _feedback_lifetime = feedback_stop.clone().drop_guard();
        let unattended = admission.unattended
            || admission.channel.as_ref().is_some_and(|policy| !policy.interactive);
        // A manual routine run is still automation: nobody is chatting with it.
        let silence_eligible = automation(Some(&admission))
            || admission.channel.as_ref().is_some_and(|policy| !policy.interactive);
        let mut identity = admission.effect_identity(&self.profile_id, &id);
        // Older receipts predate workspace binding.
        identity.workspace = identity.workspace.or_else(|| {
            lock(&session.settings).cwd.as_ref().map(|path| path.to_string_lossy().into_owned())
        });
        let mut stream = TurnStream {
            identity,
            first_tool_feedback: admission.channel.as_mut()
                .and_then(|channel| channel.first_tool_feedback.take())
                .map(|feedback| (feedback, feedback_stop.clone())),
            approval_context: admission.channel.as_ref().and_then(|channel| channel.approval_context.clone()),
            unattended,
            silence_eligible,
            hold: ReplyHold::for_turn(silence_eligible),
            id: admission.id.clone(),
            segment: 0,
            offset: 0,
            sealed: std::collections::HashSet::new(),
            tools: std::collections::HashSet::new(),
            results: std::collections::HashSet::new(),
        };
        self.emit(&session, "message.start", json!({"turn_id":stream.id}));
        self.emit(&session, "session.info", self.info(&session));
        let (tx, rx) = async_channel::bounded(1024);
        let mut queue = text_batch::EventQueue::new(rx);
        let python = if restricted || admission.mixture { None } else { tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            memory = self.prepare_python_memory(&session, &admission) => memory,
            // The provider may be busy in another chat. Run this turn without recall.
            _ = tokio::time::sleep(Duration::from_secs(60)) => None,
        }};
        let mut engine = session.engine.lock().await;
        let initial_count = engine.history().turns.len();
        let mut members = session.member_engines.lock().await;
        let preparation = self.prepare_member(&session, &summary, &engine, &mut members, &admission).await;
        let prior = engine.history().clone();
        let (result, mut history, reasoning_summaries, effective_route) = if let Err(error) = preparation {
            (Err(error), prior.clone(), Vec::new(), None)
        } else if admission.mixture {
            let mut history = prior.clone();
            let outcome = match self.mixture_plugin {
                Some(run) if !restricted && !hosted && admission.group.is_none() => {
                    run(self.library.root(), &admission.text, &cancel).await.map(|turn| {
                        history.turns.push(turn);
                        engine.accept_committed_history(history.clone());
                    })
                }
                _ => Err(anyhow::anyhow!("Mixture unavailable for this conversation")),
            };
            (outcome, history, Vec::new(), None)
        } else {
            let target = if let Some(member) = &admission.group {
                let target = members.get_mut(&member.name).expect("prepared member");
                target.accept_committed_history(prior.clone());
                target
            } else { &mut *engine };
            let prompt = match &admission.group {
                Some(member) if member.first => format!("{}\u{2063}{}\u{2063}\n\n(Group chat \"{}\": you are {}. Reply in your own voice; the other members answer after you.)", admission.text, member.display, member.title, member.display),
                _ if admission.peer_admission.is_some() => mercury_engine::references::inert(&admission.text),
                _ => admission.text.clone(),
            };
            if restricted {
                let mut visible = prior.clone();
                visible.restrict_to_text();
                target.accept_committed_history(visible);
                target.clear_native_query();
                target.set_python_memory(None);
                #[cfg(feature = "reliquary")]
                if let Some((query, _)) = &governed_query {
                    target.set_native_memory(true, Some(query.clone()));
                }
            }
            if !restricted && !lock(&session.settings).is_telegram_session() {
                selected_memory.configure_turn(target, &self.library, &session, &mut admission);
                target.set_python_memory(python.clone());
            }
            if hosted {
                let mut view = lock(&session.view);
                if peer_routes::active_claim(&view, &admission).is_none() {
                    return false;
                }
                if deadline_elapsed() || view.authority.route.check_hosted_execution(self.hosted_rooms).is_err() {
                    target.clear_native_query();
                    target.set_python_memory(None);
                    self.hold_hosted_turn_unknown(&session, &id, &mut view, &admission, HostedTurnUncertainty::LeaseExpired);
                    return false;
                }
            }
            let mut result = {
                let future = target.run_controlled_turn(config, admission.options.clone(), prompt, admission.attachments.clone(), tx, cancel.clone(), controls);
                tokio::pin!(future);
                let mut recheck = tokio::time::interval(Duration::from_millis(200));
                loop {
                    tokio::select! {
                        result=&mut future => break result,
                        _=recheck.tick(), if restricted || admission.group.is_some() => {
                            if !self.can_run_member(&admission, &summary) {
                                cancel.cancel();
                            }
                            #[cfg(feature = "reliquary")]
                            if admission.member_turn.is_none()
                                && let (Some(route), Some(login), Some(revision)) = (
                                    admission.governed_memory.as_ref(), admission.verified_login.as_ref(), governed_revision
                                )
                                && self.check_protected(route, login, reliquary_governance::Permission::Recall).ok()
                                    != Some(revision)
                            {
                                cancel.cancel();
                            }
                        },
                        event=queue.recv() => if !restricted && let Ok(event)=event {
                            self.handle_worker_event(&session, event, &mut stream, &cancel, hosted);
                        },
                    }
                }
            };
            target.clear_native_query();
            target.set_python_memory(None);
            let abandoned = result.is_err() || target.history().turns.get(initial_count).is_some_and(|turn|
                matches!(turn.status, Status::Interrupted | Status::Failed(_)));
            if (hosted || (!restricted && abandoned && !self.shutdown.is_cancelled()))
                && let Err(error) = target.release_abandoned_turn(initial_count).await
            {
                if hosted {
                    result = Err(anyhow::Error::new(mercury_engine::HostedEffectUnconfirmed)
                        .context(format!("Could not settle hosted processes: {error:#}")));
                } else {
                    self.emit(&session, "error", json!({"message":format!("Could not release abandoned processes: {error:#}")}));
                }
            }
            (
                result,
                target.history().clone(),
                target.take_reasoning_summaries(),
                target.effective_route().cloned(),
            )
        };
        feedback_stop.cancel();
        // Cancelled children may still forward events. Reject new sends before the final drain.
        queue.close();
        while let Some(event) = queue.try_recv() {
            if !restricted {
                self.handle_worker_event(&session, event, &mut stream, &cancel, hosted);
            }
        }
        // Publish the held answer once, unless it was an intentional silence.
        self.settle_finish(&session, &mut stream, restricted);
        if restricted {
            let turn = history.turns.get(initial_count).cloned();
            history = prior.clone();
            history.turns.extend(turn);
            engine.accept_committed_history(prior.clone());
        } else if admission.group.is_some() {
            engine.accept_committed_history(history.clone());
        }
        drop(members);
        let preparation = engine.take_summary_preparation();
        let mut committing_engine = (hosted || admission.loop_occurrence.is_some()).then_some(engine);
        let unconfirmed_effect = result.as_ref().is_err_and(|error| error.is::<mercury_engine::HostedEffectUnconfirmed>());
        let (status, error) = completion_status(result, history.turns.get(initial_count), &cancel);
        // A routine's intentional silence stays in the transcript and the receipt, but it is
        // not a reply a viewer or a replay may receive.
        let (text, quiet) = settled_reply(&stream, history.turns.get(initial_count), status);
        let verdict = if status == "complete" && let Some(config) = &judge_config {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => None,
                verdict = self.loop_until_verdict(&session, &admission, config, &text) => verdict,
            }
        } else {
            None
        };
        let error = if restricted {
            error.map(|_| "The configured model did not complete this turn".to_owned())
        } else {
            error
        };
        let mut payload =
            json!({"text":text,"status":status,"error":error,"partial":status!="complete"});
        mark_delivery(&mut payload, quiet, stream.hold.steered());
        if !restricted && let Some(route) = effective_route {
            payload["route"] = json!(route);
        }
        let mut capture = if admission.ordinary_chat && (selected_memory.native() || admission.governed_memory.is_some()) {
            self.pending_memory_capture(&session, &admission, initial_count, &history, reasoning_summaries)
        } else { None };
        if status != "complete" && let Some(capture) = capture.as_mut() {
            capture.memory_retention = None;
        }
        let has_capture = capture.is_some();
        let committed_ns = if status == "complete" {
            chrono::Utc::now().timestamp_nanos_opt().map(|ns| ns.max(admission.admitted_ns))
        } else {
            None
        };
        let python_capture = self.pending_python_delivery(
            &session, &admission, initial_count, &history, committed_ns, python.as_ref(),
        );
        let has_python_capture = python_capture.is_some();
        {
            let mut view = lock(&session.view);
            let Some(claim) = peer_routes::active_claim(&view, &admission) else {
                if let Some(engine) = committing_engine.as_mut() {
                    engine.accept_committed_history(prior);
                }
                eprintln!("Discarded completion for stale turn {}", admission.id);
                return false;
            };
            if hosted && (unconfirmed_effect || deadline_elapsed() || view.authority.route.check_hosted_execution(self.hosted_rooms).is_err()) {
                if let Some(engine) = committing_engine.as_mut() {
                    engine.accept_committed_history(prior);
                }
                let cause = if unconfirmed_effect { HostedTurnUncertainty::EffectUnconfirmed } else { HostedTurnUncertainty::LeaseExpired };
                self.hold_hosted_turn_unknown(&session, &id, &mut view, &admission, cause);
                return false;
            }
            let open_round = view.open_group_round(admission.group.as_ref().map(|group| group.round.as_str()));
            let mut authority = view.authority.clone();
            view.revision += 1;
            let settled = authority.member_indices(&member_ids);
            let receipt = &mut authority.receipts[claim];
            if let Some(channel) = &mut receipt.channel {
                channel.first_tool_feedback = None;
            }
            receipt.capture = capture;
            receipt.python_delivery = python_capture;
            authority.settle_members(&settled, status, &payload, committed_ns);
            if status != "complete" && let Some(group) = &admission.group { authority.cancel_group(&group.round); }
            if let Some(occurrence) = &admission.loop_occurrence
                && let Some(state) = authority.session_loop.as_mut()
            {
                let outcome = if cancel.is_cancelled() { "interrupted" } else { status };
                let verdict = verdict.map(|mut judgment| {
                    judgment.admission_floor = Some(authority.receipts.len());
                    judgment
                });
                state.settle(occurrence, outcome, &text, verdict, chrono::Utc::now().timestamp_millis());
            }
            let route = authority.route.clone();
            let check_hosted_commit = || {
                ensure!(
                    !deadline_elapsed() && route.check_hosted_execution(self.hosted_rooms).is_ok(),
                    peer_routes::HostedCommitExpired,
                );
                Ok(())
            };
            let publish = || {
                if hosted {
                    authority.persist_checked(&session.writer, &history, &check_hosted_commit)
                } else {
                    authority.persist(&session.writer, Some(&history))
                }
            };
            #[cfg(feature = "reliquary")]
            let publication = if admission.member_turn.is_none()
                && let (Some(route), Some(login), Some(revision)) = (
                    admission.governed_memory.as_ref(), admission.verified_login.as_ref(), governed_revision
                )
            {
                self.publish_protected_turn(route, login, revision, publish)
            } else {
                self.publish_member_turn(admission.member_turn.as_ref(), publish).map_err(anyhow::Error::from)
            };
            #[cfg(not(feature = "reliquary"))]
            let publication = self.publish_member_turn(admission.member_turn.as_ref(), publish).map_err(anyhow::Error::from);
            let commit = match publication {
                Ok(result) => result,
                Err(_) => {
                    payload = json!({"text":"","status":"interrupted","error":"Teams access changed","partial":true});
                    authority.interrupt_members(&settled, &payload);
                    if let Some(group) = &admission.group { authority.cancel_group(&group.round); }
                    history = prior.clone();
                    if hosted {
                        authority.persist_checked(&session.writer, &history, &check_hosted_commit)
                    } else {
                        authority.persist(&session.writer, None)
                    }
                }
            };
            let unsaved = commit.is_err();
            if let Err(error) = commit {
                if let Some(engine) = committing_engine.as_mut() {
                    engine.accept_committed_history(prior);
                }
                if error.is::<peer_routes::HostedCommitExpired>() {
                    self.hold_hosted_turn_unknown(&session, &id, &mut view, &admission, HostedTurnUncertainty::LeaseExpired);
                    return false;
                }
                // A failed commit leaves the on-disk claim uncertain. Fence this
                // session until the owner reopens and reconciles it: the reopen
                // marks the started receipt unknown instead of retrying the turn.
                let cause = storage_notice::cause(&error);
                self.readiness.unsaved_reply(&id, cause);
                eprintln!("Could not commit turn {} ({})", admission.id, cause.code());
                view.authority.mark_members_unknown(&settled);
                view.current_admission = None;
                view.correction_receipts.clear();
                payload = json!({
                    "text": payload["text"].take(),
                    "status": "error",
                    "error": storage_notice::unsaved_warning(cause),
                    "partial": true,
                    "saved": false,
                    "code": cause.code(),
                    "turn_id": admission.id,
                });
            } else {
                view.history = history.clone();
                view.authority = authority;
            }
            let questions: Vec<_> = std::mem::take(&mut view.clarifications).into_keys().collect();
            self.messaging.close_requests(&id, &questions);
            view.corrections = None;
            self.end_tool_approvals(&session, &id, &mut view, &payload["status"]);
            self.skill_curator.note_activity();
            view.running = false;
            view.cancel = None;
            view.started = None;
            // Publish under the same lock as the idle transition. A client reacting
            // to completion must see the committed receipt and consistent snapshot.
            self.emit_locked(&session, &id, &mut view, "message.complete", payload);
            view.current_admission = None;
            if unsaved {
                drop(view);
                self.emit(&session, "session.info", self.info(&session));
                return false;
            }
            self.emit_group_round_settlement_locked(&session, &id, &mut view, open_round);
        }
        drop(committing_engine);
        if status == "complete" && !restricted && !hosted && !cancel.is_cancelled()
            && let Some(work) = preparation
        {
            self.schedule_summary(&session, &admission, work, cancel.clone());
        }
        if restricted { session.engine.lock().await.accept_committed_history(history); }
        if admission.loop_occurrence.is_some() { self.scheduler_notify.notify_one(); }
        if has_capture { self.memory.wake.notify_one(); }
        if has_python_capture { self.schedule_python_delivery(&id); }
        match self.library.touch_session(&id) {
            Ok(summary)=>*lock(&session.summary)=summary,
            Err(error)=>{
                // A later admission may already be active. This warning belongs to the session.
                eprintln!("Catalog update failed for {id} ({})", storage_notice::cause(&error).code());
                self.emit_scoped_locked(&session, &id, &mut lock(&session.view), "message.warning", json!({
                    "message": storage_notice::catalog_warning(),
                    "code": "catalog_update_failed",
                    "saved": true,
                    "session_id": id.as_str(),
                }), EventScope::Session);
            }
        }
        self.notify_turn_complete(&session, status, &admission.text, &text);
        self.emit(&session, "session.info", self.info(&session));
        true
    }

    /// One streamed chunk: the durable transcript takes it at once, the viewer only
    /// after the silence hold releases it.
    fn stream_text(&self, session: &LiveSession, stream: &mut TurnStream, text: String) {
        let id = lock(&session.summary).id.clone();
        let mut view = lock(&session.view);
        // A resume at this sequence must include the text that the peer will skip on replay.
        if let Some(Entry::Assistant { text: partial, .. }) = view.history.turns.last_mut().and_then(|turn| turn.entries.last_mut()) {
            partial.push_str(&text);
        }
        if let Some(text) = stream.hold.chunk(&text) {
            self.emit_locked(session, &id, &mut view, "message.delta", json!({"text":text,"turn_id":stream.id,"segment":stream.segment,"offset":stream.offset}));
            stream.offset += text.encode_utf16().count();
        }
    }

    /// Publish held text as one unstreamed delta, keeping the segment offset consistent.
    fn publish_held(&self, session: &LiveSession, stream: &mut TurnStream, text: String) {
        self.emit(session, "message.delta", json!({"text":text,"turn_id":stream.id,
            "segment":stream.segment,"offset":stream.offset,"unstreamed":true}));
        stream.offset += text.encode_utf16().count();
    }

    /// The turn ended: publish what the hold still owns unless it was silence.
    fn settle_finish(&self, session: &LiveSession, stream: &mut TurnStream, restricted: bool) {
        // A restricted turn's reply is never broadcast, and a sent delta cannot be withdrawn.
        if restricted {
            return;
        }
        if let Some(held) = stream.hold.finish() {
            self.publish_held(session, stream, held);
        }
    }

    /// A steer closed the held reply: publish a real answer once, keep a marker quiet.
    fn settle_boundary(&self, session: &LiveSession, stream: &mut TurnStream) {
        if let Some(held) = stream.hold.boundary() {
            self.publish_held(session, stream, held);
        }
    }

    /// A snapshot is the authoritative text of the turn, including replies a non-streaming
    /// provider never sent as chunks. A tool call ends the reply: publish its narration now
    /// and keep holding the next one.
    fn settle_snapshot(&self, session: &LiveSession, stream: &mut TurnStream, turn: Option<&mercury_engine::Turn>) {
        if !stream.hold.holding() {
            return;
        }
        let Some(last) = turn.and_then(|turn| turn.entries.last()) else { return };
        match last {
            Entry::Tool { .. } => {
                if let Some(held) = stream.hold.before_tool() {
                    self.publish_held(session, stream, held);
                }
            }
            Entry::Assistant { text, .. } => stream.hold.reconcile(text),
            Entry::User { .. } => {}
        }
    }

    fn handle_worker_event(
        self: &Arc<Self>,
        session: &Arc<LiveSession>,
        event: Event,
        stream: &mut TurnStream,
        cancel: &CancellationToken,
        hosted: bool,
    ) {
        // A hosted result becomes visible when the current lease commits it.
        // Hosted work runs unattended, so tool approval is still declined.
        if hosted {
            if let Event::Approval { answer, .. } = event {
                let _ = answer.try_send(false);
            }
        } else {
            self.handle_event(session, event, stream, cancel);
        }
    }

    fn handle_event(
        self: &Arc<Self>,
        session: &Arc<LiveSession>,
        event: Event,
        stream: &mut TurnStream,
        cancel: &CancellationToken,
    ) {
        match event {
            Event::Subagent(progress) => self.emit(session, "subagent.progress", serde_json::to_value(&progress).unwrap_or_default()),
            Event::MemoryRecall(status) => self.emit(session, "memory.recall", serde_json::to_value(status).unwrap_or_default()),
            // The stock gateway sends `session.usage` with a `usage` object; this one describes the latest request.
            Event::Usage(record) => self.emit(session, "session.usage", latest_usage(record)),
            Event::PlanLimit(limit) => self.emit(session, "session.plan_limit", json!(limit)),
            Event::Warning(message) => self.emit(session, "message.warning", json!({"message":message})),
            Event::Clarification { question, choices, answer } => {
                if stream.unattended {
                    return;
                }
                let request = new_id();
                let id = lock(&session.summary).id.clone();
                let mut view = lock(&session.view);
                let payload = json!({"kind":"clarification","request_id":request,"execution_generation":view.generation,
                    "question":question,"choices":choices});
                view.clarifications.insert(request, Clarification {
                    identity: stream.identity.clone(),
                    payload:payload.clone(), expires_ms:chrono::Utc::now().timestamp_millis() + 300_000, answer,
                });
                self.emit_locked(session, &id, &mut view, "clarify.request", payload);
            }
            Event::Correction { text } => {
                self.settle_boundary(session, stream);
                self.emit(session,"message.correction",json!({"text":text,"turn_id":stream.id,"segment":stream.segment}));
                stream.segment += 1;
                stream.offset = 0;
            }
            Event::Text(text) => self.stream_text(session, stream, text),
            Event::Snapshot(history) => {
                if let Some(turn) = history.turns.last() {
                    for (index, entry) in turn.entries.iter().enumerate() {
                        match entry {
                            Entry::User { .. } => {}
                            Entry::Assistant { text, calls, .. } => {
                                if !stream.hold.holding()
                                    && !calls.is_empty()
                                    && !text.is_empty()
                                    && stream.sealed.insert(index)
                                {
                                    self.emit(session,"message.interim",json!({"text":text,"already_streamed":true,"turn_id":stream.id,"segment":stream.segment}));
                                    stream.segment += 1;
                                    stream.offset = 0;
                                }
                                for call in calls {
                                    if stream.tools.insert(call.id.clone()) {
                                        if let Some((feedback, stop)) = stream.first_tool_feedback.take()
                                            && !stop.is_cancelled()
                                        {
                                            feedback(stop);
                                        }
                                        self.emit(session,"tool.start",json!({"tool_id":call.id,"name":call.name,"args":serde_json::from_str::<Value>(&call.arguments).unwrap_or(Value::Null),"args_text":call.arguments}));
                                    }
                                }
                            }
                            Entry::Tool {
                                id, name, result, approved, ..
                            } => {
                                if stream.results.insert(id.clone()) {
                                    self.emit(session,"tool.complete",json!({"tool_id":id,"name":name,"approved":approved,"result":serde_json::from_str::<Value>(result).unwrap_or_else(|_|json!(result)),"result_text":result}));
                                }
                            }
                        }
                    }
                }
                self.settle_snapshot(session, stream, history.turns.last());
                lock(&session.view).history = history;
            }
            Event::Approval { call, answer, expires_ms } => {
                if stream.unattended { let _ = answer.try_send(false); return; }
                let tool = messaging::tool_key(&call.name, &call.arguments).ok();
                if let (Some(context), Some(tool)) = (&stream.approval_context, &tool)
                    && context.authorized(tool)
                {
                    // The channel authorized reuse for this tool. The admitting
                    // turn must still own the current route and workspace.
                    let id = lock(&session.summary).id.clone();
                    let settings = lock(&session.settings);
                    let view = lock(&session.view);
                    let allowed = self.check_prompt_identity(
                        &id, &view, settings.cwd.as_deref(), &stream.identity, &EffectActor::operator(None),
                    ).is_ok();
                    let _ = answer.try_send(allowed);
                    return;
                }
                let remaining = (expires_ms - chrono::Utc::now().timestamp_millis()).max(0) as u64;
                let deadline = tokio::time::Instant::now() + Duration::from_millis(remaining);
                let id = new_id();
                let timeout = CancellationToken::new();
                let mut command = format!("{}({})", call.name, call.arguments);
                let key = lock(&session.config).api_key.clone();
                if !key.is_empty() {
                    command = command.replace(&key, "[redacted]");
                }
                let session_id = lock(&session.summary).id.clone();
                {
                    let mut view = lock(&session.view);
                    let payload = json!({"kind":"approval","prompt_id":id,"request_id":id,"execution_generation":view.generation,
                        "choices":["once","deny"],"allow_session":false,"allow_permanent":false,"tool_name":call.name,"tool_id":call.id,
                        "command":command,"description":"Approve this Rust tool call once?","timeout_s":remaining.div_ceil(1000)});
                    view.approvals.insert(
                        id.clone(),
                        Approval {
                            payload: payload.clone(),
                            action: ApprovalAction::Tool(answer),
                            tool,
                            expires_ms,
                            timeout: timeout.clone(),
                            identity: Some(stream.identity.clone()),
                        },
                    );
                    self.emit_locked(session, &session_id, &mut view, "approval.request", payload);
                }
                // Legacy Desktop refreshes pending approval cards on session.info.
                self.emit(session, "session.info", self.info(session));
                let shared = self.clone();
                let session = session.clone();
                let cancel = cancel.clone();
                self.gateway_tasks.spawn(async move {
                    tokio::select! {
                        _=timeout.cancelled()=>return,
                        _=cancel.cancelled()=>return,
                        _=tokio::time::sleep_until(deadline)=>{},
                    }
                    shared.expire_tool_approval(&session, &session_id, &mut lock(&session.view), &id);
                });
            }
        }
    }

}

enum HostedTurnUncertainty {
    LeaseExpired,
    EffectUnconfirmed,
}

struct TurnStream {
    first_tool_feedback: Option<(messaging::FirstToolFeedback, CancellationToken)>,
    unattended: bool,
    /// A turn whose reply is not addressed to a human viewer: automation, including a
    /// routine the user triggered by hand. Interactive chats are never silence-eligible.
    silence_eligible: bool,
    /// Withholds a silence-eligible reply until its silence verdict is known.
    hold: ReplyHold,
    /// Freeze the admitting actor and route for the lifetime of this turn.
    identity: EffectIdentity,
    approval_context: Option<messaging::ToolApprovalContext>,
    id: String,
    segment: u64,
    offset: usize,
    sealed: std::collections::HashSet<usize>,
    tools: std::collections::HashSet<String>,
    results: std::collections::HashSet<String>,
}

/// The one cwd normalization shared by member authorization and the
/// handlers it gates: trim, `~` expansion, absolute-path and
/// existing-directory checks, then canonicalize, so the destination the
/// authorizer resolves is the folder the handler moves to.
fn normalize_cwd(raw: &str) -> std::result::Result<PathBuf, RpcError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(RpcError::invalid("cwd required"));
    }
    let expanded = if raw == "~" {
        std::env::var_os("HOME").map(PathBuf::from)
    } else if let Some(rest) = raw.strip_prefix("~/") {
        std::env::var_os("HOME").map(|home| PathBuf::from(home).join(rest))
    } else {
        Some(PathBuf::from(raw))
    };
    let candidate = expanded.ok_or_else(|| RpcError::invalid("cwd home directory is not available"))?;
    if !candidate.is_absolute() {
        return Err(RpcError::invalid("cwd must be an absolute path"));
    }
    let target = fs::canonicalize(&candidate)
        .map_err(|_| RpcError::invalid(format!("working directory does not exist: {raw}")))?;
    if !target.is_dir() {
        return Err(RpcError::invalid("cwd must be an existing directory"));
    }
    Ok(target)
}

fn required_string<'a>(params: &'a Value, name: &str) -> std::result::Result<&'a str, RpcError> {
    params[name]
        .as_str()
        .ok_or_else(|| RpcError::invalid(format!("{name} must be a string")))
}
fn optional_string<'a>(
    params: &'a Value,
    name: &str,
) -> std::result::Result<Option<&'a str>, RpcError> {
    if params[name].is_null() {
        Ok(None)
    } else {
        required_string(params, name).map(Some)
    }
}
fn reject_options(params: &Value, names: &[&str]) -> std::result::Result<(), RpcError> {
    for name in names {
        if let Some(value) = params.get(name)
            && !value.is_null()
            && value != &json!(false)
            && value != &json!([])
            && value != &json!("")
        {
            return Err(RpcError::unsupported(format!(
                "Explicit option {name} is not implemented by the Rust gateway"
            )));
        }
    }
    Ok(())
}

/// The provider label a session reports: an endpoint's id with the group it was chosen in,
/// the profile's provider otherwise.
fn provider_name(config: &Config, endpoint: Option<&str>, group: Option<&str>) -> String {
    match (endpoint, group) {
        (Some(id), Some(group)) => format!("{id}-{group}"),
        (Some(id), None) => id.to_owned(),
        (None, Some(group)) if config.kind == mercury_engine::ProviderKind::CliProxyApi => {
            format!("cpa-current-{group}")
        }
        _ => provider_label(config).to_owned(),
    }
}

fn provider_label(config: &Config) -> &'static str {
    if config.kind.is_plugin() {
        return config.kind.as_str();
    }
    if config.kind == mercury_engine::ProviderKind::CliProxyApi {
        return config.kind.as_str();
    }
    if config.kind.is_commandcode() {
        return "commandcode";
    }
    let base = config.base_url.trim_end_matches('/');
    if mercury_engine::portal::is_portal(base) {
        "nous"
    } else if base == mercury_engine::OPENROUTER {
        "openrouter"
    } else if base.starts_with("https://api.anthropic.com/") || base.ends_with("/messages") {
        "anthropic"
    } else if base.starts_with("https://api.openai.com/") {
        "openai"
    } else {
        "openai-compatible"
    }
}
fn tool_names() -> Vec<String> {
    mercury_engine::tools::tool_specs()
        .iter()
        .filter_map(|tool| {
            tool.pointer("/function/name")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect()
}

fn shorten(value: &str, maximum: usize) -> String {
    value.chars().take(maximum).collect()
}
struct StoredConversation {
    history: History,
    authority: Option<Authority>,
}

fn read_record(dir: &Path) -> Result<StoredConversation> {
    let (history, authority) = mercury_engine::read_conversation(dir)?;
    let authority = authority.map(serde_json::from_value).transpose().context("Could not read conversation state")?;
    Ok(StoredConversation { history, authority })
}

fn read_history(dir: &Path) -> Result<History> {
    Ok(read_record(dir)?.history)
}
fn transcript_turn_id(sid: &str, turn_index: usize, receipt: Option<&Receipt>) -> String {
    receipt.map(|receipt| receipt.id.clone()).unwrap_or_else(|| format!("{sid}-turn-{turn_index}"))
}

fn completion_status(result: Result<()>, turn: Option<&mercury_engine::Turn>, cancel: &CancellationToken)
    -> (&'static str, Option<String>)
{
    match result {
        Err(error) => ("error", Some(format!("{error:#}"))),
        Ok(()) => match turn.map(|t| &t.status) {
            None if cancel.is_cancelled() => ("interrupted", None),
            Some(Status::Complete) => ("complete", None),
            Some(Status::Interrupted) => ("interrupted", None),
            Some(Status::Failed(message)) => ("error", Some(message.clone())),
            _ => (
                "error",
                Some("The Rust runtime ended without a terminal status".into()),
            ),
        },
    }
}

/// The reply text a viewer may receive and whether the turn was an intentional silence.
/// Silence is a turn-level verdict: only the final non-empty reply decides it.
fn settled_reply(stream: &TurnStream, turn: Option<&mercury_engine::Turn>, status: &str) -> (String, bool) {
    // A human steer turns the rest of the turn into interactive delivery: its reply is
    // answered to that person even when it is the literal marker they asked for.
    let quiet = status == "complete"
        && stream.silence_eligible
        && !stream.hold.steered()
        && turn.is_some_and(mercury_engine::cron::quiet_turn);
    let text = if quiet {
        String::new()
    } else {
        turn.and_then(|turn| {
            turn.entries.iter().rev().find_map(|entry| match entry {
                Entry::Assistant { text, .. } => Some(text.clone()),
                _ => None,
            })
        })
        .unwrap_or_default()
    };
    (text, quiet)
}

/// A silenced completion is not a reply to announce or replay, and a steered one is
/// interactive delivery recorded in the durable receipt.
fn mark_delivery(payload: &mut Value, quiet: bool, steered: bool) {
    if quiet {
        payload["silenced"] = json!(true);
    }
    if steered {
        payload["interactive"] = json!(true);
    }
}

/// Whether a turn is automation: work the gateway started itself, or a routine run.
fn automation(receipt: Option<&Receipt>) -> bool {
    // An inbound user is waiting for a response even when there is no
    // interactive tool-approval channel. Keep the approval gate separate.
    receipt.is_some_and(|receipt| (receipt.unattended && !run_projection::inbound::user_request(receipt))
        || receipt.input_id.as_deref().is_some_and(|id| id.starts_with("cron:")))
}

/// A turn is still growing while its admission has no outcome (or the stored turn says so).
fn turn_running(turn: &mercury_engine::Turn, receipt: Option<&Receipt>) -> bool {
    matches!(turn.status, Status::Running) || receipt.is_some_and(|receipt| receipt.outcome.is_none())
}

/// Whether this reply must be withheld from a viewer. In an automation turn a silence
/// marker is the model's control text, and while the turn runs anything that could still
/// become one is withheld too.
fn withheld_reply(text: &str, running: bool) -> bool {
    if running {
        mercury_engine::cron::could_be_quiet_reply(text)
    } else {
        mercury_engine::cron::is_quiet_reply(text)
    }
}

/// The admission of a turn, from the durable authority.
fn turn_receipt<'a>(authority: Option<&'a Authority>, turn_index: usize) -> Option<&'a Receipt> {
    authority?.receipts.iter().rev().find(|receipt| receipt.turn_index == Some(turn_index))
}

/// The last reply a viewer may read. An automation turn's marker is not a reply, but an
/// ordinary chat that prints the literal marker keeps it.
fn visible_last_reply(history: &History, authority: Option<&Authority>) -> Option<String> {
    let index = history.turns.len().checked_sub(1)?;
    let turn = &history.turns[index];
    let receipt = turn_receipt(authority, index);
    // Select the row once, then decide about that exact row: an empty trailing entry must
    // not hide an earlier marker from the check and then return it as the preview.
    let position = turn.entries.iter().rposition(
        |entry| matches!(entry, Entry::Assistant { text, .. } if !text.trim().is_empty()),
    )?;
    let mercury_engine::Entry::Assistant { text, .. } = &turn.entries[position] else { return None };
    let steered = turn.entries[..position].iter().any(|entry| matches!(entry, Entry::User { .. }));
    if automation(receipt) && !steered && withheld_reply(text, turn_running(turn, receipt)) {
        return None;
    }
    Some(shorten(text, 160))
}

// The transcript emits one prompt row per turn and one row per entry.
fn message_count(history: &History) -> usize {
    history.turns.iter().map(|turn| 1 + turn.entries.len()).sum()
}

fn transcript(sid: &str, history: &History, authority: Option<&Authority>) -> Vec<Value> {
    transcript_page::project(sid, history, authority, 0..message_count(history))
}

fn turn_transcript<'a>(
    history: &'a History, turn_index: usize, turn_id: &'a str, receipt: Option<&'a Receipt>,
    restored_at: Option<i64>, row_offset: usize, ordinals: std::ops::Range<usize>,
) -> impl Iterator<Item = Value> + 'a {
    let turn = &history.turns[turn_index];
    // Only automation turns may be silent: work the gateway started itself (a schedule, a
    // loop, a peer) or a routine run. The admission is durable, so a reconnect or restart
    // projects the same hidden rows. Each reply is judged on its own, so a marker stays
    // hidden after a steer adds a real answer, and a literal marker in a human chat stays
    // visible.
    let automation = automation(receipt);
    let running = turn_running(turn, receipt);
    // After a stored steer the turn is interactive delivery, whatever its admission said.
    let steer_from = turn.entries.iter().position(|entry| matches!(entry, Entry::User { .. })).map(|index| index + 1);
    let compacted = u8::from(history.active_summary().is_some_and(|summary| turn_index < summary.through));
    transcript_page::entries(turn, receipt, restored_at, ordinals).map(move |(ordinal, entry, timestamp)| {
        #[cfg(test)]
        transcript_page::PROJECTED.set(transcript_page::PROJECTED.get() + 1);
        let mut message = match entry {
            None => json!({"role":"user","text":turn.prompt,"content":turn.prompt,
                "turn_index":turn_index,"attachments":turn.attachments,"model":turn.model,"status":turn.status}),
            Some(Entry::User { text }) => json!({"role":"user","text":text,"content":text}),
            Some(Entry::Assistant { text, calls, .. }) => {
                // A routine's silence marker is the model's row, not a viewer's: keep its
                // ordinal (so later row IDs and page cursors do not move) and withhold it.
                let steered = steer_from.is_some_and(|start| ordinal >= start);
                let hidden = automation && !steered && calls.is_empty() && withheld_reply(text, running);
                let mut message = if hidden {
                    json!({"role":"assistant","text":"","content":"","display_kind":"hidden"})
                } else {
                    json!({"role":"assistant","text":text,"content":text})
                };
                if !calls.is_empty() {
                    message["tool_calls"] = json!(calls.iter().map(|call|json!({"id":call.id,"type":"function",
                        "function":{"name":call.name,"arguments":call.arguments}})).collect::<Vec<_>>());
                }
                message
            }
            Some(Entry::Tool { id, name, result, approved, .. }) => {
                json!({"role":"tool","text":result,"content":result,"tool_call_id":id,"name":name,"approved":approved})
            }
        };
        message["row_id"] = json!(row_offset + ordinal + 1);
        message["turn_id"] = json!(turn_id);
        message["message_id"] = json!(format!("{turn_id}-row-{ordinal}"));
        message["model"] = json!(turn.model);
        if let Some(timestamp) = timestamp {
            message["timestamp"] = json!(timestamp);
        }
        if matches!(entry, Some(Entry::Assistant { .. } | Entry::Tool { .. }))
            && let Some(member) = receipt.and_then(|r| r.group.as_ref())
        {
            member.attribute(&mut message);
        }
        message["turn_status"] = receipt.map(|r| json!(r.outcome.as_deref().unwrap_or(&r.status))).unwrap_or_else(||json!(turn.status));
        message["compacted"] = json!(compacted);
        message
    })
}

/// One page of the live transcript in the upstream `StoredTranscriptResult` shape.
/// Latest reads anchor to a row so appends cannot shift a page. Oldest reads still use
/// offsets. `reset` stays false because this live view has no rotated
/// segment. A `subagent_id` names a child this verb does not read here, so it answers
/// `available: false` with no rows, as upstream does for a foreign child.
fn stored_transcript_page(
    library: &mercury_library::Library,
    session_id: &str,
    params: &Value,
    session: &LiveSession,
) -> std::result::Result<Value, RpcError> {
    let limit = match params.get("limit") {
        None | Some(Value::Null) => 100usize,
        Some(value) => {
            let limit = value
                .as_u64()
                .ok_or_else(|| RpcError::invalid("limit must be an integer"))?;
            usize::try_from(limit)
                .ok()
                .filter(|limit| (1..=500).contains(limit))
                .ok_or_else(|| RpcError::invalid("limit must be between 1 and 500"))?
        }
    };
    let order = match params.get("order") {
        None | Some(Value::Null) => "oldest",
        Some(value) => match value.as_str() {
            Some(order @ ("oldest" | "latest")) => order,
            _ => return Err(RpcError::invalid("order must be oldest or latest")),
        },
    };
    if let Some(inline) = params.get("inline_images")
        && !inline.is_null()
        && !inline.is_boolean()
    {
        return Err(RpcError::invalid("inline_images must be a boolean"));
    }
    if let Some(subagent_id) = optional_string(params, "subagent_id")? {
        return Ok(json!({"session_id":session_id,"rows":[],"messages":[],"count":0,
            "next_cursor":null,"reset":false,"subagent_id":subagent_id,"available":false}));
    }
    let scope = transcript_page::Scope {
        profile: &transcript_page::profile_key(library),
        session: session_id,
        view: transcript_page::View::Display,
    };
    let cursor = optional_string(params, "cursor")?;
    let view = lock(&session.view);
    let (mut rows, next_cursor) = transcript_page::stored(
        &view.history, &view.authority, scope, order == "latest", limit, cursor,
    ).map_err(RpcError::invalid)?;
    drop(view);
    for row in &mut rows {
        row["row_kind"] = json!("message");
    }
    let mut result = json!({"session_id":session_id,"count":rows.len(),
        "next_cursor":next_cursor,"reset":false});
    result["rows"] = Value::Array(rows);
    result["messages"] = result["rows"].clone();
    Ok(result)
}

// HTTP/upgrade auth. No proxy or forwarded headers can widen the local authority.
fn header_token(headers: &HeaderMap) -> Option<&str> {
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "));
    let session = headers
        .get("x-hermes-session-token")
        .and_then(|h| h.to_str().ok());
    match (bearer, session) {
        (Some(_), Some(_)) => None,
        (Some(token), None) | (None, Some(token)) => Some(token),
        _ => None,
    }
}
async fn health(
    State(shared): State<Arc<Shared>>,
    ConnectInfo(remote): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    match shared.auth.audience(shared.address, &headers, remote) {
        Ok(auth::Audience::Local) => {}
        Ok(auth::Audience::Remote) => {
            if let Err(response) =
                shared
                    .auth
                    .authorize(&shared.token, shared.address, &headers, remote)
            {
                return response;
            }
        }
        Err(status) => return status.into_response(),
    }
    let state = shared.readiness_snapshot().state;
    let (code, status) = if state == readiness::State::Ready {
        (StatusCode::OK, "ok")
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, state.as_str())
    };
    let accepting_work = state != readiness::State::Draining;
    (code, Json(json!({"state":state,"status":status,"accepting_work":accepting_work,"implementation":"mercury","version":env!("CARGO_PKG_VERSION")}))).into_response()
}
impl Shared {
    fn issue_ticket(&self) -> Option<String> {
        self.tickets.issue_owner(&self.profile_id)
    }
    #[cfg(test)]
    fn issue_scoped_ticket(&self, grant: SessionGrant) -> Option<String> {
        if grant.validate().is_err() { return None; }
        self.tickets.issue_scoped(Principal::scoped(self.profile_id.clone(), grant))
    }
    fn provider(&self) -> Config {
        lock(&self.provider).config.clone()
    }
    #[cfg(test)]
    fn provider_protocol(&self) -> Option<String> {
        lock(&self.provider).route.protocol.clone()
    }
    fn provider_route(&self) -> NativeRoute {
        lock(&self.provider).route.clone()
    }
    /// Swap the active provider. Callers pass the provenance they actually
    /// established: `Profile` only when the new credential was just written
    /// to the saved record, so `provider.get` never claims profile storage
    /// for a key that lives only in memory.
    fn replace_provider(
        &self,
        config: Config,
        route: NativeRoute,
        source: provider::Source,
    ) -> (Config, NativeRoute, bool) {
        let mut state = lock(&self.provider);
        // The model catalog belongs to the provider record, not to the selected model: writing
        // the same endpoint, credential and route again (or only moving the selection) leaves
        // the list every picker already holds valid.
        let catalog_changed = state.source != source
            || state.config.kind != config.kind
            || state.config.base_url != config.base_url
            || state.config.api_key != config.api_key
            || state.config.cliproxyapi != config.cliproxyapi
            || state.route != route;
        let old = std::mem::replace(&mut state.config, config);
        let old_route = std::mem::replace(&mut state.route, route);
        state.source = source;
        (old, old_route, catalog_changed)
    }

    /// Announce that this profile's model catalog owner changed, so every connected client
    /// re-reads the model list instead of keeping the replaced provider's models. The payload is
    /// empty like the stock gateway's: the notification names nothing a client must trust.
    pub(crate) fn announce_catalog_change(&self) {
        let _ = self.catalog_changed.send(());
    }

    /// Apply a key rotation deferred while this session was running
    /// (recorded by the model key verbs): once no turn is running, the
    /// session config takes the rotated credential. The session's
    /// endpoint scope was already re-minted and persisted when the
    /// rotation was recorded, so the next admission mints its receipt
    /// against the new key; receipts admitted earlier keep the scope
    /// they were admitted under. Lock order matches the rotation writer:
    /// settings, config, view, pending rotation.
    fn apply_pending_rotation(&self, session: &LiveSession) {
        let mut settings = lock(&session.settings);
        let mut config = lock(&session.config);
        let view = lock(&session.view);
        if view.running {
            return;
        }
        let Some(rotation) = lock(&session.pending_rotation).take() else {
            return;
        };
        config.api_key.clone_from(&rotation.api_key);
        config.base_url.clone_from(&rotation.config.base_url);
        config.kind = rotation.config.kind;
        if let Some(endpoint) = &mut settings.model_endpoint
            && let Ok(fresh) =
                provider_catalog::ModelEndpoint::new(endpoint.id.clone(), &config)
            && fresh != *endpoint
        {
            *endpoint = fresh;
            if let Err(error) = settings.save(&session.dir) {
                eprintln!("Could not save the rotated session provider: {error:#}");
            }
        }
    }
}

#[derive(Deserialize)]
struct TicketQuery {
    profile: Option<String>,
}

async fn mint_ticket(
    access: auth::Access,
    State(shared): State<Arc<Shared>>,
    Query(query): Query<TicketQuery>,
) -> Response {
    if !rest::profile_matches(&shared, query.profile.as_deref(), false) {
        return auth::error(StatusCode::FORBIDDEN, "This gateway serves a different profile");
    }
    shared.tickets.mint(access, &shared.profile_id)
}
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct WsQuery {
    token: Option<String>,
    ticket: Option<String>,
    native_dial: Option<String>,
    profile: Option<String>,
}
async fn upgrade(
    State(shared): State<Arc<Shared>>,
    ConnectInfo(remote): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(query): Query<WsQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    let (audience, desktop_access) = match shared.auth.audience(shared.address, &headers, remote) {
        Ok(audience) => (audience, None),
        Err(status) => {
            // Stock Desktop's file-origin socket uses a single query token and the legacy protocol.
            let access = if query.ticket.is_none()
                && query.native_dial.is_none()
                && !headers.contains_key(header::SEC_WEBSOCKET_PROTOCOL)
                && auth::credential_count(&headers) == 0
                && let Some(token) = query.token.as_deref()
            {
                shared.auth.authorize_stock_desktop_socket(&headers, remote, token)
            } else {
                None
            };
            let Some(access) = access else {
                return status.into_response();
            };
            (access.audience, Some(access))
        }
    };
    if !rest::profile_matches(&shared, query.profile.as_deref(), false) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let offered = headers.get_all(header::SEC_WEBSOCKET_PROTOCOL);
    if offered.iter().any(|value| value.to_str().is_err()) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let protocols: Vec<_> = offered.iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let protocol_tickets: Vec<_> = protocols
        .iter()
        .filter_map(|p| p.strip_prefix(TICKET_PREFIX))
        .collect();
    let canonical = query.native_dial.is_some() || protocols.contains(&PROTOCOL);
    if !protocol_tickets.is_empty()
        && (protocol_tickets.len() != 1 || !protocols.contains(&PROTOCOL))
    {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let credentials = if audience == auth::Audience::Remote {
        auth::credential_count(&headers)
    } else {
        headers.get_all(header::AUTHORIZATION).iter().count()
            + headers.get_all("x-hermes-session-token").iter().count()
    };
    let sources = usize::from(query.token.is_some())
        + usize::from(query.ticket.is_some())
        + credentials
        + protocol_tickets.len();
    if sources != 1 {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let ticket = if let Some(access) = desktop_access {
        Some(auth::Ticket::from_access(access, &shared.profile_id))
    } else if let Some(ticket) = query.ticket.as_deref().or_else(|| protocol_tickets.first().copied()) {
        let Some(ticket) = shared.tickets.redeem(ticket, audience, &shared.profile_id, query.native_dial.is_some() && protocols.contains(&PROTOCOL)).filter(|ticket| shared.auth.permits_ticket(ticket)) else {
            return StatusCode::UNAUTHORIZED.into_response();
        };
        Some(ticket)
    } else if audience == auth::Audience::Local && !canonical
        && query.token.as_deref().or_else(|| header_token(&headers))
            .is_some_and(|token| same_secret(token, &shared.token))
    {
        None
    } else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if shared.connections.fetch_add(1, Ordering::AcqRel) >= MAX_CONNECTIONS {
        shared.connections.fetch_sub(1, Ordering::AcqRel);
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    }
    let upgraded = ws.max_message_size(6 * 1024 * 1024).max_frame_size(6 * 1024 * 1024);
    let upgraded = if protocols.contains(&PROTOCOL) {
        upgraded.protocols([PROTOCOL])
    } else {
        upgraded
    };
    let handler = shared.gateway_tasks.token();
    let failed = Arc::downgrade(&shared);
    upgraded
        .on_failed_upgrade(move |_| {
            if let Some(shared) = failed.upgrade() { shared.connections.fetch_sub(1, Ordering::AcqRel); }
        })
        .on_upgrade(move |socket| async move {
            let (revoked, _finished) = ticket.as_ref().map_or_else(|| {
                let cancelled = CancellationToken::new();
                (cancelled.clone(), cancelled.drop_guard())
            }, auth::Ticket::watch_session);
            serve_socket(shared, socket, canonical, ticket.as_ref(), revoked).await;
            drop(handler);
        })
        .into_response()
}

const SOCKET_CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

async fn close_websocket<S, Item>(sink: &mut S)
where
    S: futures_util::Sink<Item> + Unpin,
{
    // Closing flushes buffered output too, including a write that already
    // timed out. A stalled peer must not keep the owner alive during teardown.
    let _ = tokio::time::timeout(SOCKET_CLOSE_TIMEOUT, sink.close()).await;
}

async fn serve_socket(shared: Arc<Shared>, socket: WebSocket, canonical: bool, ticket: Option<&auth::Ticket>, revoked: CancellationToken) {
    let (mut sink, mut source) = socket.split();
    let (tx, mut rx) = mpsc::channel::<SocketReply>(256);
    let stop = shared.shutdown.child_token();
    let mut principal = ticket.and_then(auth::Ticket::principal)
        .unwrap_or_else(|| Principal::full(shared.profile_id.clone(), "legacy".into()));
    // The upgrade accepts a ticketless connection only after local token validation.
    principal.socket_auth = Some(ticket.map_or(permissions::SocketAuth::DirectLocalToken, |_| permissions::SocketAuth::Ticket));
    let peer = Peer {
        id: new_id(),
        events: Arc::default(),
        stop: stop.clone(),
        canonical,
        local_native: canonical && ticket.is_some_and(auth::Ticket::local_native),
        provider_admin: ticket.is_none_or(auth::Ticket::provider_admin),
        verified_identity: ticket.and_then(auth::Ticket::verified_identity).cloned(),
        member: ticket.and_then(auth::Ticket::member),
        principal: Some(principal),
        allow_unattached: false,
    };
    let mut ready = json!({"jsonrpc":"2.0","method":"event","params":{"type":"gateway.ready","payload":{
        "skin":{},"change_events":false,"heartbeat":true,"replay_epoch":shared.epoch,"session_authority":canonical,
        "instance_id":shared.instance_id,"profile_id":shared.profile_id,"authority_epoch":shared.authority_epoch,
        "actor_id":peer.principal.as_ref().map(|principal| &principal.actor)}}});
    if let Some(identity) = &peer.verified_identity {
        ready["params"]["payload"]["identity"] = json!(identity.identity());
    }
    if let Some(actor) = peer.member {
        ready["params"]["payload"]["member_id"] = json!(actor.member());
        ready["params"]["payload"]["policy_profile_id"] = json!(actor.profile());
    }
    let _ = tx.try_send(SocketReply { frame: ready.into(), resume: None });
    let writer_stop = stop.clone();
    let writer_revoked = revoked.clone();
    let writer_shared = Arc::clone(&shared);
    let writer_peer = peer.clone();
    let events = peer.events.clone();
    let mut catalog_changed = shared.catalog_changed.subscribe();
    let writer = tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(200));
        let mut observed = writer_peer.member.and_then(|actor| writer_shared.auth.teams.current(&actor).ok());
        loop {
            tokio::select! {
                _ = writer_revoked.cancelled() => break,
                _ = writer_stop.cancelled() => break,
                _ = tick.tick(), if writer_peer.member.is_some() => {
                    let actor = writer_peer.member.expect("member timer is enabled");
                    let Ok(revision) = writer_shared.auth.teams.current(&actor) else { break };
                    if observed != Some(revision) {
                        observed = Some(revision);
                        writer_shared.detach_withdrawn_access(&writer_peer, &actor).await;
                        let notice = json!({"jsonrpc":"2.0","method":"event","params":{
                            "type":"teams.policy.changed","payload":{"revision":revision}
                        }});
                        if publish_socket_frame(
                            &writer_shared, &mut sink, &writer_peer, notice.into(), &writer_revoked,
                        ).await.is_err() {
                            break;
                        }
                    }
                }
                reply = rx.recv() => {
                    let Some(reply) = reply else { break };
                    let delivered = publish_socket_frame(
                        &writer_shared, &mut sink, &writer_peer, reply.frame, &writer_revoked,
                    ).await;
                    let Ok(delivered) = delivered else { break };
                    // A reply superseded by a policy change cannot release its stream.
                    if delivered && let Some((sid, generation)) = reply.resume {
                        events.unpause(&sid, generation);
                    }
                }
                event = events.next() => {
                    let _delivery = stage_timings::stage(StageName::Delivery);
                    if publish_socket_event(
                        &writer_shared, &mut sink, &writer_peer, &event, &writer_revoked,
                    ).await.is_err() {
                        break;
                    }
                }
                // A replaced catalog is not session-scoped: every socket on this profile hears it,
                // and a client on a backend that never sends it simply revalidates on open.
                changed = catalog_changed.recv() => {
                    if changed.is_ok() {
                        let notice = json!({"jsonrpc":"2.0","method":"event","params":{
                            "type":"model_catalog.changed","payload":{}}});
                        if publish_socket_frame(
                            &writer_shared, &mut sink, &writer_peer, notice.into(), &writer_revoked,
                        ).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
        rx.close();
        writer_stop.cancel();
        if writer_peer.member.is_some_and(|actor| matches!(
            writer_shared.auth.teams.current(&actor),
            Err(reliquary_governance::PolicyError::Denied)
        )) {
            let close = axum::extract::ws::CloseFrame { code: 4403, reason: "teams_membership_withdrawn".into() };
            let _ = tokio::time::timeout(SOCKET_CLOSE_TIMEOUT, sink.send(Message::Close(Some(close)))).await;
        }
        close_websocket(&mut sink).await;
    });
    // Keep dispatch ordered while the reader continues polling WebSocket
    // control frames. The bounded queue applies backpressure during bursts.
    let (requests, queued) = mpsc::channel(8);
    let read = async {
        loop {
            let incoming = tokio::select! {
                biased;
                _ = revoked.cancelled() => break,
                _ = stop.cancelled() => break,
                frame = source.next() => frame,
            };
            match incoming {
                Some(Ok(Message::Text(raw))) => {
                    let parsed = serde_json::from_str::<Value>(&raw);
                    let enqueue = async {
                        // This endpoint is stateless. Its client uses it for
                        // liveness while ordinary requests are queued.
                        if parsed.as_ref().is_ok_and(|frame| {
                            frame["jsonrpc"] == "2.0" && frame["method"] == "gateway.ping"
                        }) {
                            match socket_reply(&shared, &peer, parsed).await {
                                Some(reply) => tx.send(reply).await.is_ok(),
                                None => true,
                            }
                        } else {
                            requests.send(parsed).await.is_ok()
                        }
                    };
                    let accepted = tokio::select! {
                        biased;
                        _ = revoked.cancelled() => false,
                        _ = stop.cancelled() => false,
                        accepted = enqueue => accepted,
                    };
                    if !accepted {
                        break;
                    }
                }
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                Some(Ok(_)) => {}
            }
        }
        stop.cancel();
    };
    let dispatch = socket_dispatch::dispatch_requests(
        queued,
        tx.clone(),
        stop.clone(),
        |id| peer.events.is_live(id),
        {
            let shared = shared.clone();
            let peer = peer.clone();
            move |request| {
                let (shared, peer) = (shared.clone(), peer.clone());
                async move { socket_reply(&shared, &peer, request).await }
            }
        },
    );
    tokio::join!(read, dispatch);
    stop.cancel();
    for (sid, session) in shared.sessions.lock().await.iter() {
        peer.unsubscribe(session, sid);
    }
    let _ = writer.await;
    shared.connections.fetch_sub(1, Ordering::AcqRel);
}

fn visible_replay_event(event: &Value, can_view_requests: bool) -> Value {
    if can_view_requests || !teams::is_approval_event(event) {
        return event.clone();
    }
    json!({
        "type":"session.event_redacted",
        "seq":event["seq"],
        "session_id":event["session_id"],
        "replay_epoch":event["replay_epoch"],
        "authority_epoch":event["authority_epoch"],
    })
}

struct SocketReply {
    frame: OutgoingFrame,
    resume: Option<(String, u64)>,
}

async fn publish_socket_event<S>(
    shared: &Shared,
    sink: &mut S,
    peer: &Peer,
    event: &str,
    revoked: &CancellationToken,
) -> Result<(), ()>
where
    S: Sink<Message> + Unpin,
{
    if peer.member.is_some() {
        let value: Value = serde_json::from_str(event).map_err(|_| ())?;
        return publish_socket_frame(shared, sink, peer, value.into(), revoked)
            .await
            .map(|_| ());
    }
    // Native and verified-owner sessions can send the shared, already encoded event.
    tokio::select! {
        biased;
        _ = revoked.cancelled() => Err(()),
        _ = peer.stop.cancelled() => Err(()),
        result = tokio::time::timeout(Duration::from_secs(10), sink.send(Message::Text(event.into()))) => {
            result.map_err(|_| ())?.map_err(|_| ())
        }
    }
}

async fn publish_socket_frame<S>(
    shared: &Shared,
    sink: &mut S,
    peer: &Peer,
    frame: OutgoingFrame,
    revoked: &CancellationToken,
) -> Result<bool, ()>
where
    S: Sink<Message> + Unpin,
{
    let publish = async {
        futures_util::future::poll_fn(|cx| std::pin::Pin::new(&mut *sink).poll_ready(cx))
            .await.map_err(|_| ())?;
        let send = |sink: &mut S, value: &Value| {
            std::pin::Pin::new(sink).start_send(Message::Text(value.to_string().into())).map_err(|_| ())
        };
        let delivered = if let Some(actor) = peer.member {
            let scope = match frame.value["params"]["session_id"].as_str() {
                Some(id) => {
                    let Ok(summary) = shared.library.session(id) else { return Ok(false) };
                    let Ok(scope) = shared.member_session_scope(actor.profile(), &summary) else { return Ok(false) };
                    Some(scope)
                }
                None => None,
            };
            shared.publish_member_frame(&actor, scope, frame, |value| send(sink, value))?
        } else {
            #[cfg(feature = "reliquary")]
            let delivered = if frame.revision.is_some() {
                let actor = peer.verified_identity.as_ref().and_then(|login| shared.protected_reply_actor(login)).ok_or(())?;
                shared.publish_member_frame(&actor, None, frame, |value| send(sink, value))?
            } else {
                send(sink, &frame.value)?;
                true
            };
            #[cfg(not(feature = "reliquary"))]
            let delivered = {
                send(sink, &frame.value)?;
                true
            };
            delivered
        };
        sink.flush().await.map_err(|_| ())?;
        Ok(delivered)
    };
    tokio::select! {
        biased;
        _ = revoked.cancelled() => Err(()),
        _ = peer.stop.cancelled() => Err(()),
        result = tokio::time::timeout(Duration::from_secs(10), publish) => result.unwrap_or(Err(())),
    }
}

async fn socket_reply(
    shared: &Arc<Shared>,
    peer: &Peer,
    parsed: serde_json::Result<Value>,
) -> Option<SocketReply> {
    let mut revision = None;
    let (id, result, resume) = match parsed {
        Err(_) => (
            Value::Null,
            Err(RpcError::new(-32700, "parse_error", "Invalid JSON")),
            None,
        ),
        Ok(frame) => {
            let id = frame.get("id").cloned().unwrap_or(Value::Null);
            if peer.events.consume_client_reply(&frame) {
                return None;
            }
            if frame["jsonrpc"] != "2.0"
                || !frame["method"].is_string()
                || !(id.is_null() || id.is_string() || id.is_number())
            {
                (
                    id,
                    Err(RpcError::new(
                        -32600,
                        "invalid_request",
                        "Expected a JSON-RPC 2.0 method request",
                    )),
                    None,
                )
            } else {
                let method = frame["method"].as_str().unwrap_or("");
                if frame.get("id").is_none()
                    && matches!(method, "session.resume" | "session.activate" | "session.events.since")
                {
                    return None;
                }
                let params = frame.get("params").cloned().unwrap_or_else(|| json!({}));
                let protected_read = governed_memory::METHODS.contains(&method)
                    || (method == "plugins.memory.archive_search"
                        && shared.requires_governed_memory().unwrap_or(true));
                let before = peer.member.and_then(|actor| shared.auth.teams.current(&actor).ok());
                #[cfg(feature = "reliquary")]
                let before = if protected_read && peer.member.is_none() {
                    peer.verified_identity.as_ref().and_then(|login| shared.protected_reply_actor(login))
                        .and_then(|actor| shared.auth.teams.current(&actor).ok())
                } else { before };
                let result = if (peer.member.is_some() || protected_read) && before.is_none() {
                    Err(teams::denied())
                } else {
                    shared.dispatch(method, &params, peer).await.map_err(|error| {
                        if peer.member.is_some() && error.code == -32603 {
                            RpcError::internal("The gateway could not complete this operation")
                        } else {
                            error
                        }
                    })
                };
                if result.is_ok() {
                    revision = if method == "teams.apply" {
                        peer.member.and_then(|_| serde_json::from_value(result.as_ref().ok()?["revision"].clone()).ok())
                    } else {
                        before
                    };
                }
                let resume = if result.is_ok() && matches!(method, "session.resume" | "session.activate") {
                    params["session_id"].as_str().and_then(|sid| {
                        peer.events.paused_generation(sid).map(|generation| (sid.to_owned(), generation))
                    })
                } else {
                    None
                };
                frame.get("id")?;
                (id, result, resume)
            }
        }
    };
    let value = match result {
        Ok(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
        Err(error) => json!({"jsonrpc":"2.0","id":id,"error":error.value()}),
    };
    Some(SocketReply { frame: OutgoingFrame { value, revision }, resume })
}

#[cfg(test)]
mod socket_tests;

#[cfg(test)]
mod scoped_projection_tests;

#[cfg(test)]
fn install_python_fixture(root: &Path, mut record: mercury_engine::plugins::Installed) {
    use mercury_engine::plugins::{CatalogEntry, PluginProvenance, PluginSource};
    let generation = "generation-0000000000000000";
    let packages = root.join("plugin-data").join(&record.name)
        .join("python-package-generations").join(generation);
    fs::create_dir_all(&packages).unwrap();
    let source = PluginSource::from_catalog(&CatalogEntry {
        repo: "https://example.test/fixtures/plugins".into(), sha: "f".repeat(40), ..Default::default()
    }).unwrap();
    record.sha = source.commit.clone();
    record.python_package_generation = Some(generation.into());
    record.provenance = Some(PluginProvenance::capture(
        source, &root.join("plugins").join(&record.name), &[], Some(&packages),
    ).unwrap());
    fs::write(root.join("plugins/installed.json"), serde_json::to_vec(&[record]).unwrap()).unwrap();
}
