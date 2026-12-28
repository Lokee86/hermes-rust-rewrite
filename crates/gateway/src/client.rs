//! Native asynchronous port of the shared JSON-RPC gateway transport.
//!
//! Replay semantics live in [`crate::replay`] and are checked against fixtures
//! executed by the original TypeScript client. This module supplies real Rust
//! WebSockets, concurrent request IDs/deadlines, request cancellation, heartbeat,
//! open-request redelivery and per-session history barriers. No UI is invented.

pub mod bot_delivery;

use crate::replay::{BarrierState, REPLAY_REQUEST_TIMEOUT_MS, ReplayAction, ReplayMachine};
use futures_util::{SinkExt, StreamExt};
use rustls::pki_types::pem::PemObject;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fmt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{broadcast, mpsc, oneshot, watch},
    time::timeout,
};
use tokio_tungstenite::{
    Connector, connect_async_tls_with_config,
    tungstenite::{Message, client::IntoClientRequest, http::HeaderValue},
};
use tokio_util::sync::CancellationToken;

fn loopback(url: &reqwest::Url) -> bool {
    url.host_str().is_some_and(|host| {
        host == "localhost" || host.trim_matches(['[', ']']).parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
    })
}

fn local_gateway_url(origin: &str) -> Result<reqwest::Url, ClientError> {
    let url = reqwest::Url::parse(origin)
        .map_err(|_| ClientError::Transport("invalid gateway origin"))?;
    if !matches!(url.scheme(), "http" | "https") || !loopback(&url) || !url.username().is_empty()
        || url.password().is_some() || url.query().is_some() || url.fragment().is_some()
    {
        return Err(ClientError::Transport("expected an HTTP or HTTPS loopback origin"));
    }
    Ok(url)
}

pub(crate) fn local_origin(origin: &str) -> Result<reqwest::Url, ClientError> {
    let url = local_gateway_url(origin)?;
    if url.path() != "/" {
        return Err(ClientError::Transport("expected an HTTP or HTTPS loopback origin"));
    }
    Ok(url)
}

fn reuse_existing_connection(allowed: bool) -> Result<(), ClientError> {
    if allowed {
        Ok(())
    } else {
        Err(ClientError::Transport("close the active gateway connection before connecting to this authority"))
    }
}

fn build_client_config(
    ca: Option<&Path>,
    pin: Option<&[u8]>,
) -> Result<rustls::ClientConfig, ClientError> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|_| ClientError::Transport("could not configure gateway TLS"))?;
    if let Some(der) = pin {
        let verifier = Arc::new(PinnedVerifier {
            der: der.to_vec(),
            provider,
        });
        return Ok(
            builder
                .dangerous()
                .with_custom_certificate_verifier(verifier)
                .with_no_client_auth(),
        );
    }
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if let Some(path) = ca {
        let certs = rustls::pki_types::CertificateDer::pem_file_iter(path)
            .map_err(|_| ClientError::Transport("could not read gateway CA certificate"))?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(|_| ClientError::Transport("could not parse gateway CA certificate"))?;
        for cert in certs {
            roots
                .add(cert)
                .map_err(|_| ClientError::Transport("gateway CA certificate is not a valid root"))?;
        }
    }
    Ok(builder.with_root_certificates(roots).with_no_client_auth())
}

fn client_config(
    ca: Option<&Path>,
    pin: Option<&[u8]>,
) -> Result<Arc<rustls::ClientConfig>, ClientError> {
    Ok(Arc::new(build_client_config(ca, pin)?))
}

/// A TLS connector for a private gateway CA or a pinned certificate, or the
/// default WebPKI roots when neither is configured.
pub fn tls_connector(
    ca: Option<&Path>,
    pin: Option<&[u8]>,
) -> Result<Option<Connector>, ClientError> {
    if ca.is_none() && pin.is_none() {
        return Ok(None);
    }
    Ok(Some(Connector::Rustls(client_config(ca, pin)?)))
}

/// A preconfigured rustls client for a private CA or pinned certificate.
pub fn tls_client_config(
    ca: Option<&Path>,
    pin: Option<&[u8]>,
) -> Result<rustls::ClientConfig, ClientError> {
    build_client_config(ca, pin)
}

/// A certificate a gateway presented before the user trusted it.
#[derive(Clone, Debug)]
pub struct TlsCertificate {
    pub origin: String,
    pub fingerprint: String,
    pub der: Vec<u8>,
}

fn certificate_fingerprint(der: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, der)
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Complete a TLS handshake without verifying trust and return the leaf
/// certificate. Used only to ask the user before any credential is sent.
pub async fn probe_tls(origin: &str) -> Result<TlsCertificate, ClientError> {
    let base = reqwest::Url::parse(origin)
        .map_err(|_| ClientError::Transport("invalid gateway origin"))?;
    if base.scheme() != "https" || base.host_str().is_none() {
        return Err(ClientError::Transport("gateway TLS probe requires an HTTPS URL"));
    }
    let capture = Arc::new(Mutex::new(None));
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = Arc::new(CaptureVerifier {
        capture: capture.clone(),
        provider,
    });
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|_| ClientError::Transport("could not configure gateway TLS"))?
    .dangerous()
    .with_custom_certificate_verifier(verifier)
    .with_no_client_auth();
    let client = reqwest::Client::builder()
        .use_preconfigured_tls(config)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(6))
        .build()
        .map_err(|_| ClientError::Transport("could not create gateway TLS probe"))?;
    let health = format!("{}/health", origin.trim_end_matches('/'));
    let _ = client.get(health).send().await;
    let der = lock(&capture).take()
        .ok_or(ClientError::Transport("gateway did not present a TLS certificate"))?;
    Ok(TlsCertificate {
        origin: origin.trim_end_matches('/').to_owned(),
        fingerprint: certificate_fingerprint(&der),
        der,
    })
}

#[derive(Debug)]
struct PinnedVerifier {
    der: Vec<u8>,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl rustls::client::danger::ServerCertVerifier for PinnedVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> std::result::Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        if end_entity.as_ref() == self.der.as_slice() {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(
                "gateway certificate changed; approve the new certificate".into(),
            ))
        }
    }
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[derive(Debug)]
struct CaptureVerifier {
    capture: Arc<Mutex<Option<Vec<u8>>>>,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl rustls::client::danger::ServerCertVerifier for CaptureVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> std::result::Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        *lock(&self.capture) = Some(end_entity.as_ref().to_vec());
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
pub const APPROVAL_RESPOND_TIMEOUT: Duration = Duration::from_secs(300);
pub const DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
pub const DEFAULT_HEARTBEAT_DEADLINE: Duration = Duration::from_secs(45);

type PendingReply = oneshot::Sender<Result<Value, ClientError>>;
struct PendingCall {
    method: String,
    reply: PendingReply,
}
type BarrierKey = (u64, String);
type BarrierSender = watch::Sender<Option<bool>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionState {
    Idle,
    Connecting,
    Open,
    Closed,
    Error,
}
#[derive(Debug, Clone)]
pub enum ClientMessage {
    Event(Value),
    ServerRequest {
        id: String,
        method: String,
        params: Value,
        replayed: bool,
        response: ServerResponse,
    },
    State(ConnectionState),
}
/// First response wins across clones and repeated listings of the same open request.
/// Answers belong to the connection that delivered the request. A new socket may reuse ids.
#[derive(Clone)]
pub struct ServerResponse {
    generation: u64,
    inner: Weak<Inner>,
    id: String,
    /// Shared by all handles for this round. Lock the connection before this flag.
    settled: Arc<Mutex<bool>>,
}
impl fmt::Debug for ServerResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ServerResponse")
    }
}
impl ServerResponse {
    pub fn respond(&self, result: Value) -> Result<(), ClientError> {
        self.send(json!({"result":result}))
    }
    pub fn fail(&self, code: i64, message: &str) -> Result<(), ClientError> {
        self.send(json!({"error":{"code":code,"message":message}}))
    }
    fn send(&self, mut frame: Value) -> Result<(), ClientError> {
        let inner = self.inner.upgrade().ok_or(ClientError::NotConnected)?;
        let socket = lock(&inner.connection);
        let mut settled = lock(&self.settled);
        if *settled {
            return Ok(());
        }
        let connection = socket
            .as_ref()
            .filter(|connection| connection.generation == self.generation)
            .ok_or(ClientError::NotConnected)?;
        frame["jsonrpc"] = json!("2.0");
        frame["id"] = json!(self.id);
        connection.tx.try_send(frame)
            .map_err(|_| ClientError::Transport("server response could not be queued"))?;
        *settled = true;
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub enum ClientError {
    NotConnected,
    Cancelled,
    Timeout,
    Unauthorized,
    Transport(&'static str),
    Rpc {
        code: Option<i64>,
        message: String,
        data: Value,
    },
}
impl ClientError {
    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Rpc { data, .. } => data["reason"].as_str(),
            Self::Unauthorized => Some("unauthorized"),
            _ => None,
        }
    }
}
impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotConnected => f.write_str("gateway not connected"),
            Self::Cancelled => f.write_str("request cancelled"),
            Self::Timeout => f.write_str("gateway request timed out"),
            Self::Unauthorized => f.write_str("gateway credentials expired or were withdrawn"),
            Self::Transport(message) => f.write_str(message),
            Self::Rpc { message, .. } => f.write_str(message),
        }
    }
}
impl std::error::Error for ClientError {}

#[derive(Clone)]
pub struct ClientOptions {
    pub replay: bool,
    /// Set only when the subscriber handles and answers ServerRequest messages.
    pub server_requests: bool,
    pub connect_timeout: Duration,
    pub request_timeout: Duration,
    pub heartbeat_interval: Duration,
    pub heartbeat_deadline: Duration,
    /// Additional PEM root certificate for a private gateway CA.
    pub tls_ca: Option<PathBuf>,
    /// Exact leaf certificate (DER) accepted by the user on first use.
    pub tls_pin: Option<Vec<u8>>,
}
impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            replay: true,
            server_requests: false,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            heartbeat_interval: DEFAULT_HEARTBEAT_INTERVAL,
            heartbeat_deadline: DEFAULT_HEARTBEAT_DEADLINE,
            tls_ca: None,
            tls_pin: None,
        }
    }
}

/// A history read must wait until replay and its parked live frames finish.
/// `false` means the owning socket died, so that history read must be discarded.
pub struct ReplayBarrier {
    receiver: watch::Receiver<Option<bool>>,
}
impl ReplayBarrier {
    pub async fn wait(mut self) -> bool {
        loop {
            if let Some(valid) = *self.receiver.borrow_and_update() {
                return valid;
            }
            if self.receiver.changed().await.is_err() {
                return false;
            }
        }
    }
}

/// One multiplexed connection owner. Explicitly reconnect with a fresh ticket;
/// like upstream, the outer owner decides retry timing after invalidation.
pub struct GatewayClient {
    inner: Arc<Inner>,
}
struct Connection {
    responses: HashMap<String, Arc<Mutex<bool>>>,
    generation: u64,
    allow_reuse: bool,
    tx: mpsc::Sender<Value>,
    stop: CancellationToken,
}
struct Inner {
    options: ClientOptions,
    connection: Mutex<Option<Connection>>,
    connect_guard: tokio::sync::Mutex<()>,
    processing: Mutex<()>,
    socket_generation: AtomicU64,
    next_id: AtomicU64,
    pending: Mutex<HashMap<String, PendingCall>>,
    replay: Mutex<ReplayMachine>,
    barriers: Mutex<HashMap<BarrierKey, BarrierSender>>,
    events: broadcast::Sender<ClientMessage>,
    state: watch::Sender<ConnectionState>,
}
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}
impl Default for GatewayClient {
    fn default() -> Self {
        Self::new(ClientOptions::default())
    }
}
impl GatewayClient {
    pub fn new(options: ClientOptions) -> Self {
        let (events, _) = broadcast::channel(2048);
        let (state, _) = watch::channel(ConnectionState::Idle);
        Self {
            inner: Arc::new(Inner {
                replay: Mutex::new(ReplayMachine::new(options.replay)),
                options,
                connection: Mutex::new(None),
                connect_guard: tokio::sync::Mutex::new(()),
                processing: Mutex::new(()),
                socket_generation: AtomicU64::new(0),
                next_id: AtomicU64::new(0),
                pending: Mutex::new(HashMap::new()),
                barriers: Mutex::new(HashMap::new()),
                events,
                state,
            }),
        }
    }
    pub fn subscribe(&self) -> broadcast::Receiver<ClientMessage> {
        self.inner.events.subscribe()
    }
    pub fn connection_state(&self) -> ConnectionState {
        self.inner.state.borrow().clone()
    }
    pub fn watch_state(&self) -> watch::Receiver<ConnectionState> {
        self.inner.state.subscribe()
    }
    pub fn watermarks(&self) -> Value {
        lock(&self.inner.replay).watermarks()
    }
    pub fn session_replay_barrier(&self, sid: &str) -> Option<ReplayBarrier> {
        let machine = lock(&self.inner.replay);
        match machine.barrier(sid) {
            BarrierState::Absent => None,
            BarrierState::Invalid => {
                let (_, receiver) = watch::channel(Some(false));
                Some(ReplayBarrier { receiver })
            }
            BarrierState::Pending(generation) => {
                let mut barriers = lock(&self.inner.barriers);
                let sender = barriers
                    .entry((generation, sid.into()))
                    .or_insert_with(|| watch::channel(None).0);
                Some(ReplayBarrier {
                    receiver: sender.subscribe(),
                })
            }
        }
    }
    /// A public/legacy ws:// or wss:// URL. Errors never include a credential URL.
    pub async fn connect(&self, url: &str) -> Result<(), ClientError> {
        let parsed = reqwest::Url::parse(url).map_err(|_| {
            ClientError::Transport("gateway connect requires a ws:// or wss:// URL")
        })?;
        if !matches!(parsed.scheme(), "ws" | "wss") {
            return Err(ClientError::Transport(
                "gateway connect requires a ws:// or wss:// URL",
            ));
        }
        let loopback = matches!(parsed.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
        if parsed.scheme() == "ws" && !loopback {
            return Err(ClientError::Transport(
                "remote gateway WebSockets must use wss://",
            ));
        }
        let request = url
            .into_client_request()
            .map_err(|_| ClientError::Transport("invalid gateway WebSocket request"))?;
        self.open(request, true, self.connector()?).await
    }
    /// Mint the actual upstream 30-second ticket and remove it from the URL;
    /// it travels only in the native WebSocket subprotocol. Loopback only.
    pub async fn connect_native(&self, origin: &str, token: &str) -> Result<(), ClientError> {
        self.connect_ticketed(origin, token, false).await
    }
    /// A remote Mercury gateway (Settings › Gateways › Remote): the same one-use
    /// ticket handshake over HTTPS to any host, with an optional path prefix
    /// such as `/mercury`. Plain HTTP stays loopback-only so a session token
    /// never crosses a network unencrypted.
    pub async fn connect_remote(&self, origin: &str, token: &str) -> Result<(), ClientError> {
        self.connect_ticketed(origin, token, true).await
    }
    fn connector(&self) -> Result<Option<Connector>, ClientError> {
        let ca = self.inner.options.tls_ca.as_deref();
        let pin = self.inner.options.tls_pin.as_deref();
        if ca.is_none() && pin.is_none() {
            return Ok(None);
        }
        Ok(Some(Connector::Rustls(client_config(ca, pin)?)))
    }
    async fn connect_ticketed(&self, origin: &str, token: &str, remote: bool) -> Result<(), ClientError> {
        let base = reqwest::Url::parse(origin)
            .map_err(|_| ClientError::Transport("invalid gateway origin"))?;
        let loopback = loopback(&base);
        let scheme_ok = if remote { base.scheme() == "https" || (base.scheme() == "http" && loopback) } else { matches!(base.scheme(), "http" | "https") && loopback };
        if !scheme_ok
            || !base.username().is_empty()
            || base.password().is_some()
            || base.query().is_some()
            || base.fragment().is_some()
            || (!remote && !crate::host::valid_mount(base.path().trim_end_matches('/')))
        {
            return Err(ClientError::Transport(if remote {
                "remote gateway URL must be HTTPS (or HTTP on this computer)"
            } else {
                "native gateway origin must be an HTTP or HTTPS loopback origin"
            }));
        }
        let prefix = base.path().trim_end_matches('/').to_owned();
        let allow_reuse = prefix.is_empty() || !crate::host::valid_mount(&prefix);
        if let Some(connection) = lock(&self.inner.connection).as_ref() {
            return reuse_existing_connection(allow_reuse && connection.allow_reuse);
        }
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(self.inner.options.connect_timeout);
        if let Some(pin) = self.inner.options.tls_pin.as_deref() {
            builder = builder.use_preconfigured_tls(build_client_config(None, Some(pin))?);
        } else if let Some(ca) = self.inner.options.tls_ca.as_deref() {
            let pem = std::fs::read(ca)
                .map_err(|_| ClientError::Transport("could not read gateway CA certificate"))?;
            for cert in reqwest::Certificate::from_pem_bundle(&pem)
                .map_err(|_| ClientError::Transport("could not parse gateway CA certificate"))?
            {
                builder = builder.add_root_certificate(cert);
            }
        }
        let http = if remote { builder } else { builder.no_proxy() }
            .build()
            .map_err(|_| ClientError::Transport("could not create native ticket client"))?;
        let response = http
            .post(
                base.join(&format!("{prefix}/api/auth/ws-ticket"))
                    .map_err(|_| ClientError::Transport("invalid ticket endpoint"))?,
            )
            .bearer_auth(token)
            .send()
            .await
            .map_err(|_| ClientError::Transport("native gateway ticket request failed"))?;
        if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            return Err(ClientError::Unauthorized);
        }
        if !response.status().is_success() {
            return Err(ClientError::Transport("native gateway ticket was refused"));
        }
        let ticket: Value = response
            .json()
            .await
            .map_err(|_| ClientError::Transport("native gateway returned an invalid ticket"))?;
        let ticket = ticket["ticket"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or(ClientError::Transport("native gateway returned no ticket"))?;
        self.open_ticket(base, &prefix, ticket, allow_reuse).await
    }
    pub(crate) async fn connect_local_grant(&self, api_base: &str, ticket: &str) -> Result<(), ClientError> {
        self.connect_local_ticket(api_base, ticket, false).await
    }
    pub(crate) async fn connect_scoped_grant(&self, api_base: &str, ticket: &str) -> Result<(), ClientError> {
        self.connect_local_ticket(api_base, ticket, true).await
    }
    async fn connect_local_ticket(&self, api_base: &str, ticket: &str, scoped: bool) -> Result<(), ClientError> {
        let base = local_gateway_url(api_base)?;
        let mount = base.path().trim_end_matches('/').to_owned();
        if !crate::host::valid_mount(&mount) {
            return Err(ClientError::Transport("invalid local profile mount"));
        }
        self.open_ticket(base, &mount, ticket, !scoped && mount.is_empty()).await
    }
    async fn open_ticket(&self, mut base: reqwest::Url, prefix: &str, ticket: &str, allow_reuse: bool) -> Result<(), ClientError> {
        base.set_scheme(if base.scheme() == "https" { "wss" } else { "ws" })
            .map_err(|_| ClientError::Transport("invalid native WebSocket origin"))?;
        base.set_path(&format!("{prefix}/api/ws"));
        base.set_query(Some("native_dial=1"));
        let mut request = base
            .as_str()
            .into_client_request()
            .map_err(|_| ClientError::Transport("invalid native WebSocket request"))?;
        request.headers_mut().insert(
            "sec-websocket-protocol",
            HeaderValue::from_str(&format!(
                "hermes-gateway-v1, hermes-gateway-ticket.{ticket}"
            ))
            .map_err(|_| ClientError::Transport("invalid native ticket"))?,
        );
        self.open(request, allow_reuse, self.connector()?).await
    }
    async fn open(
        &self,
        request: tokio_tungstenite::tungstenite::http::Request<()>,
        allow_reuse: bool,
        connector: Option<Connector>,
    ) -> Result<(), ClientError> {
        let _guard = self.inner.connect_guard.lock().await;
        if let Some(connection) = lock(&self.inner.connection).as_ref() {
            return reuse_existing_connection(allow_reuse && connection.allow_reuse);
        }
        let generation = self.inner.socket_generation.fetch_add(1, Ordering::AcqRel) + 1;
        self.inner.set_state(ConnectionState::Connecting);
        let opening = timeout(
            self.inner.options.connect_timeout,
            connect_async_tls_with_config(request, None, false, connector),
        )
        .await;
        let (socket, _) = match opening {
            Ok(Ok(socket)) => socket,
            Ok(Err(_)) => {
                self.inner.set_state(ConnectionState::Error);
                return Err(ClientError::Transport("WebSocket error before open"));
            }
            Err(_) => {
                self.inner.set_state(ConnectionState::Error);
                return Err(ClientError::Transport("WebSocket open timed out"));
            }
        };
        if generation != self.inner.socket_generation.load(Ordering::Acquire) {
            return Err(ClientError::Cancelled);
        }
        let (tx, mut rx) = mpsc::channel::<Value>(256);
        let stop = CancellationToken::new();
        let _processing = lock(&self.inner.processing);
        *lock(&self.inner.connection) = Some(Connection {
            responses: HashMap::new(),
            generation,
            allow_reuse,
            tx,
            stop: stop.clone(),
        });
        let actions = {
            let mut replay = lock(&self.inner.replay);
            let actions = replay.opened();
            self.inner.install_barriers(&replay, &actions);
            actions
        };
        self.inner.apply(actions);
        self.inner.set_state(ConnectionState::Open);
        drop(_processing);
        let inner = self.inner.clone();
        tokio::spawn(async move {
            let (mut sink, mut source) = socket.split();
            let mut last_inbound = Instant::now();
            let mut last_tick = Instant::now();
            let mut ping = 0u64;
            let mut heartbeat = false;
            let interval = inner.options.heartbeat_interval;
            let mut ticks = tokio::time::interval(if interval.is_zero() {
                Duration::from_secs(86400)
            } else {
                interval
            });
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                let outbound = tokio::select! {
                    _=stop.cancelled()=>break,
                    value=rx.recv()=>value,
                    frame=source.next()=>{
                        match frame {
                            Some(Ok(Message::Text(text)))=>{
                                last_inbound=Instant::now();
                                if let Ok(frame)=serde_json::from_str::<Value>(&text) {
                                    if frame["method"]=="event" && frame["params"]["type"]=="gateway.ready" && frame["params"]["payload"]["heartbeat"]==true {heartbeat=true;}
                                    inner.frame(generation,frame);
                                }
                            }
                            Some(Ok(Message::Close(close))) => {
                                if close.is_some_and(|close| u16::from(close.code) == 4403 && close.reason == "teams_membership_withdrawn") {
                                    inner.frame(generation, json!({"method":"event","params":{"type":"teams.membership.withdrawn","payload":{}}}));
                                }
                                break;
                            }
                            Some(Ok(_))=>{last_inbound=Instant::now();}
                            Some(Err(_))|None=>break,
                        }
                        continue;
                    }
                    _=ticks.tick()=>{
                        let now=Instant::now();let late=!interval.is_zero()&&now.duration_since(last_tick).as_secs_f64()>=interval.as_secs_f64()*1.5;last_tick=now;
                        if !heartbeat||interval.is_zero()||inner.options.heartbeat_deadline.is_zero() {continue;}
                        // As upstream: any inbound frame is life; suspend/throttle
                        // gets one fresh probe rather than an immediate disconnect.
                        if late {last_inbound=now;}
                        if now.duration_since(last_inbound)>=inner.options.heartbeat_deadline {break;}
                        ping+=1;Some(json!({"jsonrpc":"2.0","id":format!("heartbeat-{ping}"),"method":"gateway.ping","params":{}}))
                    }
                };
                let Some(frame) = outbound else {
                    break;
                };
                let sent = tokio::select! {
                    _ = stop.cancelled() => false,
                    result = timeout(Duration::from_secs(10), sink.send(Message::Text(frame.to_string().into()))) => matches!(result, Ok(Ok(()))),
                };
                if !sent {
                    break;
                }
            }
            rx.close();
            inner.disconnect_generation(generation);
            crate::close_websocket(&mut sink).await;
        });
        Ok(())
    }
    pub async fn request(&self, method: &str, params: Value) -> Result<Value, ClientError> {
        self.request_with_cancel(method, params, self.inner.options.request_timeout, None)
            .await
    }
    pub async fn request_with_cancel(
        &self,
        method: &str,
        params: Value,
        deadline: Duration,
        cancel: Option<&CancellationToken>,
    ) -> Result<Value, ClientError> {
        self.inner.request(method, params, deadline, cancel).await
    }
    pub fn close(&self) {
        self.inner.disconnect();
    }
}
impl Drop for GatewayClient {
    fn drop(&mut self) {
        self.inner.disconnect();
    }
}

impl Inner {
    fn set_state(&self, state: ConnectionState) {
        if *self.state.borrow() != state {
            self.state.send_replace(state.clone());
            let _ = self.events.send(ClientMessage::State(state));
        }
    }
    fn install_barriers(&self, _replay: &ReplayMachine, actions: &[ReplayAction]) {
        let mut barriers = lock(&self.barriers);
        for action in actions {
            if let ReplayAction::Request {
                session_id,
                generation,
                ..
            } = action
            {
                barriers
                    .entry((*generation, session_id.clone()))
                    .or_insert_with(|| watch::channel(None).0);
            }
        }
    }
    fn apply(self: &Arc<Self>, actions: Vec<ReplayAction>) {
        let mut barriers = Vec::new();
        for action in actions {
            match action {
                ReplayAction::Dispatch { event } => {
                    let _ = self.events.send(ClientMessage::Event(event));
                }
                ReplayAction::Barrier {
                    session_id,
                    generation,
                    valid,
                } => {
                    barriers.push((generation, session_id, valid));
                }
                ReplayAction::Request {
                    session_id,
                    params,
                    generation,
                } => {
                    let inner = self.clone();
                    tokio::spawn(async move {
                        let result = inner
                            .request(
                                "session.events.since",
                                params,
                                Duration::from_millis(REPLAY_REQUEST_TIMEOUT_MS),
                                None,
                            )
                            .await;
                        let _processing = lock(&inner.processing);
                        let actions = match result {
                            Ok(result) => {
                                lock(&inner.replay).completed(&session_id, generation, result)
                            }
                            Err(error) => {
                                lock(&inner.replay).failed(&session_id, generation, error.reason())
                            }
                        };
                        inner.apply(actions);
                    });
                }
            }
        }
        for (generation, session_id, valid) in barriers {
            if let Some(sender) = lock(&self.barriers).remove(&(generation, session_id)) {
                sender.send_replace(Some(valid));
            }
        }
    }
    fn disconnect_generation(self: &Arc<Self>, generation: u64) {
        let _processing = lock(&self.processing);
        let mut connection = lock(&self.connection);
        if connection
            .as_ref()
            .is_none_or(|connection| connection.generation != generation)
        {
            return;
        }
        if let Some(connection) = connection.take() {
            connection.stop.cancel();
        }
        self.finish_disconnect();
    }
    fn disconnect(self: &Arc<Self>) {
        let _processing = lock(&self.processing);
        let mut connection = lock(&self.connection);
        if let Some(connection) = connection.take() {
            connection.stop.cancel();
        }
        self.finish_disconnect();
    }
    fn finish_disconnect(self: &Arc<Self>) {
        self.socket_generation.fetch_add(1, Ordering::AcqRel);
        let actions = lock(&self.replay).closed();
        self.apply(actions);
        for (_, call) in lock(&self.pending).drain() {
            let _ = call.reply.send(Err(ClientError::NotConnected));
        }
        self.set_state(ConnectionState::Closed);
    }
    async fn request(
        &self,
        method: &str,
        params: Value,
        deadline: Duration,
        cancel: Option<&CancellationToken>,
    ) -> Result<Value, ClientError> {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(ClientError::Cancelled);
        }
        let (tx, id, result) = {
            // Disconnect holds this lock through draining pending replies. Keep
            // registration in the same critical section as selecting its socket.
            let connection = lock(&self.connection);
            let tx = connection.as_ref().map(|connection| connection.tx.clone())
                .ok_or(ClientError::NotConnected)?;
            let id = format!("r{}", self.next_id.fetch_add(1, Ordering::Relaxed) + 1);
            let (reply, result) = oneshot::channel();
            lock(&self.pending).insert(
                id.clone(),
                PendingCall {
                    method: method.to_owned(),
                    reply,
                },
            );
            (tx, id, result)
        };
        let _registration = PendingRegistration {
            inner: self,
            id: id.clone(),
        };
        let response = async {
            tx.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
                .await
                .map_err(|_| ClientError::NotConnected)?;
            result.await.map_err(|_| ClientError::NotConnected)?
        };
        let never = CancellationToken::new();
        let cancellation = cancel.unwrap_or(&never);
        let result = tokio::select! {
            _=cancellation.cancelled()=>Err(ClientError::Cancelled),
            result=async {if deadline.is_zero(){response.await}else{timeout(deadline,response).await.map_err(|_|ClientError::Timeout)?}}=>result,
        };
        result
    }
    fn deliver_request(
        self: &Arc<Self>,
        id: &str,
        method: &str,
        params: Option<&Value>,
        replayed: bool,
    ) {
        let response = {
            let mut socket = lock(&self.connection);
            let Some(connection) = socket.as_mut() else { return };
            // MCP calls are individual RPCs, not replayable questions. The peer can reuse
            // an id on its next call, but all copies of this response still share one answer.
            let settled = if method == "client.mcp" {
                Arc::default()
            } else {
                let answered = connection.responses.entry(id.into()).or_default();
                if *lock(answered) {
                    return;
                }
                answered.clone()
            };
            ServerResponse {
                generation: connection.generation,
                inner: Arc::downgrade(self),
                id: id.into(),
                settled,
            }
        };
        if !self.options.server_requests || self.events.receiver_count() == 0 {
            let _ = response.fail(-32601, "no handler for server request");
            return;
        }
        let _ = self.events.send(ClientMessage::ServerRequest {
            id: id.into(),
            method: method.into(),
            params: params
                .filter(|p| p.is_object())
                .cloned()
                .unwrap_or_else(|| json!({})),
            replayed,
            response,
        });
    }
    fn frame(self: &Arc<Self>, generation: u64, mut frame: Value) {
        let _processing = lock(&self.processing);
        if lock(&self.connection)
            .as_ref()
            .is_none_or(|connection| connection.generation != generation)
        {
            return;
        }
        if frame["method"] == "event"
            && let Some(event) = frame.get_mut("params").filter(|p| p["type"].is_string())
        {
            if event["type"] == "gateway.ready" && self.options.server_requests {
                let inner = self.clone();
                tokio::spawn(async move {
                    let _ = inner
                        .request(
                            "client.capabilities",
                            json!({"server_requests":true}),
                            inner.options.request_timeout,
                            None,
                        )
                        .await;
                });
            }
            let actions = lock(&self.replay).live(event.take());
            self.apply(actions);
            return;
        }
        if let (Some(id), Some(method)) = (frame["id"].as_str(), frame["method"].as_str()) {
            self.deliver_request(id, method, frame.get("params"), false);
            return;
        }
        let Some(id) = frame["id"].as_str() else {
            return;
        };
        let Some(call) = lock(&self.pending).remove(id) else {
            return;
        };
        let result = if let Some(error) = frame.get("error") {
            Err(ClientError::Rpc {
                code: error["code"].as_i64(),
                message: error["message"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Mercury RPC failed")
                    .into(),
                data: error.get("data").cloned().unwrap_or(Value::Null),
            })
        } else {
            let result = frame.get("result").cloned().unwrap_or(Value::Null);
            let authoritative =
                matches!(call.method.as_str(), "session.resume" | "session.activate");
            self.deliver_open_requests(&result, authoritative);
            Ok(result)
        };
        let _ = call.reply.send(result);
    }
    /// Deliver the server requests a replay result still lists as open. Only an
    /// authoritative attach clears a prior answer, because a write is not acceptance.
    fn deliver_open_requests(self: &Arc<Self>, result: &Value, authoritative: bool) {
        for request in result["open_requests"].as_array().into_iter().flatten() {
            if let (Some(id), Some(method)) = (request["id"].as_str(), request["method"].as_str())
            {
                if authoritative && let Some(connection) = lock(&self.connection).as_mut()
                    && connection.responses.get(id).is_some_and(|settled| *lock(settled))
                {
                    connection.responses.remove(id);
                }
                self.deliver_request(id, method, request.get("params"), true);
            }
        }
    }
}

struct PendingRegistration<'a> {
    inner: &'a Inner,
    id: String,
}
impl Drop for PendingRegistration<'_> {
    fn drop(&mut self) {
        lock(&self.inner.pending).remove(&self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn synthetic_connection() -> (GatewayClient, mpsc::Receiver<Value>) {
        synthetic_connection_with(ClientOptions::default())
    }

    fn synthetic_connection_with(options: ClientOptions) -> (GatewayClient, mpsc::Receiver<Value>) {
        let client = GatewayClient::new(options);
        let (tx, rx) = mpsc::channel(16);
        *lock(&client.inner.connection) = Some(Connection {
            responses: HashMap::new(),
            allow_reuse: true,
            generation: 1,
            tx,
            stop: CancellationToken::new(),
        });
        client.inner.set_state(ConnectionState::Open);
        (client, rx)
    }

    fn reconnected(client: &GatewayClient) -> mpsc::Receiver<Value> {
        let (tx, rx) = mpsc::channel(16);
        *lock(&client.inner.connection) = Some(Connection {
            responses: HashMap::new(),
            allow_reuse: true,
            generation: 2,
            tx,
            stop: CancellationToken::new(),
        });
        client.inner.set_state(ConnectionState::Open);
        rx
    }

    fn open_question(id: &str) -> Value {
        json!({"id":id,"method":"clarify.ask","params":{"session_id":"screen"}})
    }

    async fn request_frame(outgoing: &mut mpsc::Receiver<Value>, method: &str) -> String {
        let frame = tokio::time::timeout(Duration::from_secs(5), outgoing.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(frame["method"], method);
        frame["id"].as_str().unwrap().to_owned()
    }

    async fn next_server_request(
        events: &mut broadcast::Receiver<ClientMessage>,
        expected: &str,
    ) -> (bool, ServerResponse) {
        loop {
            let message = tokio::time::timeout(Duration::from_secs(5), events.recv())
                .await
                .unwrap()
                .unwrap();
            match message {
                ClientMessage::State(_) => continue,
                ClientMessage::ServerRequest {
                    id,
                    method,
                    replayed,
                    response,
                    ..
                } => {
                    assert_eq!(id, expected);
                    assert_eq!(method, "clarify.ask");
                    return (replayed, response);
                }
                other => panic!("expected a server request, got {other:?}"),
            }
        }
    }

    fn delivery(deadline_ms: i64) -> bot_delivery::PendingBotTurn {
        bot_delivery::PendingBotTurn::new("target", "session", 7, crate::PeerIdentity {
            agent: "worker".into(), tenant: "team".into(), actor: "sender".into(), context_id: "room".into(),
        }, "question", deadline_ms).unwrap()
    }

    #[tokio::test]
    async fn bot_delivery_never_pushes_to_an_unsupported_peer_or_replays_an_unknown_effect() {
        let mut turn = delivery(chrono::Utc::now().timestamp_millis() + 30_000);
        for case in ["wrong-profile", "no-lookup", "no-submit", "wrong-room", "unknown", "missing", "changed"] {
            let (mut client, mut wire) = synthetic_connection();
            let inner = client.inner.clone();
            let request_id = turn.request_id().to_owned();
            let response = tokio::spawn(async move {
                while let Some(request) = wire.recv().await {
                    let mut reply = json!({"id":request["id"]});
                    reply["result"] = match request["method"].as_str().unwrap() {
                        "runtime.describe" => json!({"profile_id":if case == "wrong-profile" { "other" } else { "target" }}),
                        "rpc.discover" => match case {
                            "no-lookup" => json!({"methods":["peer.submit"]}),
                            "no-submit" => json!({"methods":["peer.result"]}),
                            _ => json!({"methods":["peer.result","peer.submit"]}),
                        },
                        "peer.result" if case == "missing" => {
                            reply["error"] = json!({"code":4004,"data":{"reason":"not_found"}});
                            Value::Null
                        }
                        "peer.result" => json!({
                            "ref":{"profile_id":"target","session_id":"session"},
                            "request_id":request_id, "route_generation":7, "status":"unknown",
                            "admission_id":if case == "changed" {"second"} else {"first"},
                            "peer":{"tenant":"team","actor":"sender","agent":"worker",
                                "context_id":if case == "wrong-room" {"other"} else {"room"}},
                        }),
                        unexpected => panic!("unexpected request {unexpected} for {case}"),
                    };
                    let end = match case {
                        "wrong-profile" => true,
                        "no-lookup" | "no-submit" => request["method"] == "rpc.discover",
                        _ => request["method"] == "peer.result",
                    };
                    inner.frame(1, reply);
                    if end { return wire; }
                }
                panic!("lost connection");
            });
            let cancel = CancellationToken::new();
            let result = tokio::time::timeout(Duration::from_secs(2),
                turn.deliver(&mut client, "question", &cancel)).await.unwrap();
            if case == "unknown" {
                assert_eq!(result.unwrap()["status"], "unknown");
            } else {
                assert!(result.is_err(), "{case}");
            }
            assert!(response.await.unwrap().try_recv().is_err(), "{case} must not send another request");
        }
    }

    #[tokio::test]
    async fn bot_delivery_keeps_the_original_deadline_and_cancels_without_sending() {
        let (mut client, mut wire) = synthetic_connection();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let now = chrono::Utc::now().timestamp_millis();
        let mut turn = delivery(now + 30_000);
        assert!(matches!(turn.deliver(&mut client, "question", &cancel).await, Err(ClientError::Cancelled)));
        let saved = serde_json::to_value(delivery(now - 1)).unwrap();
        let mut expired: bot_delivery::PendingBotTurn = serde_json::from_value(saved).unwrap();
        let live = CancellationToken::new();
        assert!(matches!(expired.deliver(&mut client, "question", &live).await, Err(ClientError::Timeout)));
        assert!(wire.try_recv().is_err());
        let mut short = delivery(chrono::Utc::now().timestamp_millis() + 100);
        let result = timeout(Duration::from_secs(2), short.deliver(&mut client, "question", &live)).await.unwrap();
        assert!(matches!(result, Err(ClientError::Timeout)));
        assert!(lock(&client.inner.pending).is_empty());
    }

    #[test]
    fn disconnect_cannot_pass_a_request_waiting_to_register_its_reply() {
        let (client, _outgoing) = synthetic_connection();
        let pending = lock(&client.inner.pending);
        let requesting = client.inner.clone();
        let request = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(
                requesting.request("synthetic.racing", json!({}), Duration::from_secs(2), None),
            )
        });
        // Hold reply registration at its real mutex. The request must retain
        // its selected connection until that registration becomes visible.
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut connection_held = false;
        while Instant::now() < deadline {
            if client.inner.connection.try_lock().is_err() {
                connection_held = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let disconnecting = client.inner.clone();
        let disconnect = std::thread::spawn(move || disconnecting.disconnect());
        drop(pending);
        disconnect.join().unwrap();
        let result = request.join().unwrap();
        assert!(connection_held, "disconnect must serialize with selecting a socket and registering its reply");
        assert!(matches!(result, Err(ClientError::NotConnected)));
        assert!(lock(&client.inner.pending).is_empty());
    }

    #[tokio::test]
    async fn response_handles_send_once_and_have_no_secret_debug_fields() {
        let (client, mut outgoing) = synthetic_connection();
        let response = ServerResponse {
            generation: 1,
            inner: Arc::downgrade(&client.inner),
            id: "synthetic-request".into(),
            settled: Arc::new(Mutex::new(false)),
        };
        let duplicate = response.clone();
        response.respond(json!({"choice":"once"})).unwrap();
        duplicate.fail(-32603, "ignored second answer").unwrap();
        assert_eq!(
            outgoing.recv().await.unwrap(),
            json!({"jsonrpc":"2.0","id":"synthetic-request","result":{"choice":"once"}})
        );
        assert!(outgoing.try_recv().is_err());
        assert_eq!(format!("{response:?}"), "ServerResponse");
    }
    #[tokio::test]
    async fn an_answer_that_could_not_be_queued_is_sent_on_retry() {
        let (client, mut outgoing) = synthetic_connection();
        let response = ServerResponse {
            generation: 1,
            inner: Arc::downgrade(&client.inner),
            id: "synthetic-request".into(),
            settled: Arc::new(Mutex::new(false)),
        };
        let connection = lock(&client.inner.connection).take();
        assert!(matches!(response.respond(json!({"choice":"once"})), Err(ClientError::NotConnected)));
        assert!(matches!(response.clone().respond(json!({"choice":"once"})), Err(ClientError::NotConnected)),
            "a failed answer is not reported as sent");
        *lock(&client.inner.connection) = connection;
        response.respond(json!({"choice":"once"})).unwrap();
        assert_eq!(outgoing.recv().await.unwrap()["result"]["choice"], "once");
    }

    #[tokio::test]
    async fn deadline_cancel_and_dropped_future_retire_pending_requests() {
        let (client, mut outgoing) = synthetic_connection();
        let result = client
            .request_with_cancel("synthetic.never", json!({}), Duration::from_millis(1), None)
            .await;
        assert!(matches!(result, Err(ClientError::Timeout)));
        assert!(lock(&client.inner.pending).is_empty());
        let timed_out = outgoing.recv().await.unwrap();
        client.inner.frame(
            1,
            json!({"jsonrpc":"2.0","id":timed_out["id"],"result":{"late":true}}),
        );
        assert_eq!(client.watermarks(), json!({}));
        let cancel = CancellationToken::new();
        let mut future = Box::pin(client.request_with_cancel(
            "synthetic.cancel",
            json!({}),
            Duration::from_secs(30),
            Some(&cancel),
        ));
        tokio::select! {result=&mut future=>panic!("request settled before cancellation: {result:?}"),frame=outgoing.recv()=>assert_eq!(frame.unwrap()["method"],"synthetic.cancel")}
        cancel.cancel();
        assert!(matches!(future.await, Err(ClientError::Cancelled)));
        assert!(lock(&client.inner.pending).is_empty());
        let mut dropped = Box::pin(client.request_with_cancel(
            "synthetic.dropped",
            json!({}),
            Duration::from_secs(30),
            None,
        ));
        tokio::select! {result=&mut dropped=>panic!("request settled before drop: {result:?}"),frame=outgoing.recv()=>assert_eq!(frame.unwrap()["method"],"synthetic.dropped")}
        drop(dropped);
        assert!(lock(&client.inner.pending).is_empty());
    }
    #[tokio::test]
    async fn invalid_connection_errors_do_not_echo_credential_urls() {
        let client = GatewayClient::default();
        let error = client
            .connect("https://synthetic.invalid/?token=synthetic-secret")
            .await
            .unwrap_err();
        assert!(!error.to_string().contains("synthetic-secret"));
        assert!(
            client
                .connect_native("https://synthetic.invalid", "synthetic-secret")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn independent_mcp_calls_can_reuse_a_completed_rpc_id() {
        let (client, mut outgoing) = synthetic_connection_with(ClientOptions {
            server_requests: true,
            ..ClientOptions::default()
        });
        let mut events = client.subscribe();
        for result in ["listed", "called"] {
            client.inner.deliver_request("rpc", "client.mcp", None, false);
            let ClientMessage::ServerRequest { response, .. } = events.try_recv().unwrap() else {
                panic!("expected an MCP request");
            };
            let duplicate = response.clone();
            response.respond(json!(result)).unwrap();
            duplicate.fail(-1, "duplicate").unwrap();
            assert_eq!(outgoing.try_recv().unwrap()["result"], result);
            assert!(outgoing.try_recv().is_err());
        }
        assert!(lock(&client.inner.connection).as_ref().unwrap().responses.is_empty());
    }

    #[tokio::test]
    async fn repeated_listings_share_one_answer_until_the_request_is_reopened() {
        let (client, mut outgoing) = synthetic_connection_with(ClientOptions {
            server_requests: true,
            ..ClientOptions::default()
        });
        let mut events = client.subscribe();
        let open = json!({"open_requests":[open_question("srq-repeat")]});
        // hello, a history page and a live repeat can all arrive before the user answers.
        client.inner.deliver_open_requests(&open, false);
        let (_, early) = next_server_request(&mut events, "srq-repeat").await;
        client.inner.deliver_open_requests(&open, false);
        let (_, page) = next_server_request(&mut events, "srq-repeat").await;
        client.inner.deliver_open_requests(&open, true);
        let (_, resume) = next_server_request(&mut events, "srq-repeat").await;
        client.inner.frame(1, open_question("srq-repeat"));
        let (_, delayed) = next_server_request(&mut events, "srq-repeat").await;

        page.respond(json!("first")).unwrap();
        early.fail(-1, "duplicate").unwrap();
        resume.respond(json!("duplicate")).unwrap();
        assert_eq!(outgoing.recv().await.unwrap()["result"], "first");
        assert!(outgoing.try_recv().is_err());

        client.inner.deliver_open_requests(&open, true);
        let (_, reopened) = next_server_request(&mut events, "srq-repeat").await;
        delayed.respond(json!("stale")).unwrap();
        reopened.respond(json!("new")).unwrap();
        assert_eq!(outgoing.recv().await.unwrap()["result"], "new");
        assert!(outgoing.try_recv().is_err());
    }

    #[tokio::test]
    async fn open_server_requests_are_re_delivered_only_by_an_authoritative_attach() {
        let (client, mut outgoing) = synthetic_connection_with(ClientOptions {
            server_requests: true,
            ..ClientOptions::default()
        });
        let mut events = client.subscribe();

        // client.hello lists the open question; the early answer is not acceptance.
        let hello = {
            let inner = client.inner.clone();
            tokio::spawn(async move {
                inner
                    .request("client.hello", json!({}), Duration::from_secs(5), None)
                    .await
            })
        };
        let hello_id = request_frame(&mut outgoing, "client.hello").await;
        client.inner.frame(
            1,
            json!({"jsonrpc":"2.0","id":hello_id,"result":{"open_requests":[open_question("srq-open")]}}),
        );
        hello.await.unwrap().unwrap();
        let (replayed, early) = next_server_request(&mut events, "srq-open").await;
        assert!(replayed);
        early.respond(json!({"answer":"too-early"})).unwrap();
        let sent = outgoing.recv().await.unwrap();
        assert_eq!(sent["id"], "srq-open");
        assert_eq!(sent["result"]["answer"], "too-early");

        // A live repeat and a follow-up session.events.since page stay hidden.
        client.inner.frame(
            1,
            json!({"jsonrpc":"2.0","id":"srq-open","method":"clarify.ask","params":{"session_id":"screen"}}),
        );
        assert!(matches!(
            events.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        let since = {
            let inner = client.inner.clone();
            tokio::spawn(async move {
                inner
                    .request(
                        "session.events.since",
                        json!({"session_id":"screen","since_seq":2}),
                        Duration::from_secs(5),
                        None,
                    )
                    .await
            })
        };
        let since_id = request_frame(&mut outgoing, "session.events.since").await;
        client.inner.frame(
            1,
            json!({"jsonrpc":"2.0","id":since_id,"result":{"open_requests":[open_question("srq-open")]}}),
        );
        since.await.unwrap().unwrap();
        assert!(matches!(
            events.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));

        // session.resume is authoritative: the still-open question is delivered again.
        let resumed = {
            let inner = client.inner.clone();
            tokio::spawn(async move {
                inner
                    .request(
                        "session.resume",
                        json!({"session_id":"screen"}),
                        Duration::from_secs(5),
                        None,
                    )
                    .await
            })
        };
        let resume_id = request_frame(&mut outgoing, "session.resume").await;
        client.inner.frame(
            1,
            json!({"jsonrpc":"2.0","id":resume_id,"result":{"open_requests":[open_question("srq-open")]}}),
        );
        resumed.await.unwrap().unwrap();
        let (replayed, accepted) = next_server_request(&mut events, "srq-open").await;
        assert!(replayed);
        accepted.respond(json!({"answer":"accepted"})).unwrap();
        let sent = outgoing.recv().await.unwrap();
        assert_eq!(sent["id"], "srq-open");
        assert_eq!(sent["result"]["answer"], "accepted");
    }

    #[tokio::test]
    async fn a_no_handler_failure_before_attach_is_cleared_by_session_activate() {
        let (client, mut outgoing) = synthetic_connection_with(ClientOptions {
            server_requests: true,
            ..ClientOptions::default()
        });
        // No subscriber: the live frame fails with method-not-found and counts as answered.
        client.inner.frame(
            1,
            json!({"jsonrpc":"2.0","id":"srq-nh","method":"clarify.ask","params":{"session_id":"screen"}}),
        );
        let failed = outgoing.recv().await.unwrap();
        assert_eq!(failed["id"], "srq-nh");
        assert_eq!(failed["error"]["code"], -32601);

        let mut events = client.subscribe();
        assert!(matches!(
            events.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        let activated = {
            let inner = client.inner.clone();
            tokio::spawn(async move {
                inner
                    .request(
                        "session.activate",
                        json!({"session_id":"screen"}),
                        Duration::from_secs(5),
                        None,
                    )
                    .await
            })
        };
        let activate_id = request_frame(&mut outgoing, "session.activate").await;
        client.inner.frame(
            1,
            json!({"jsonrpc":"2.0","id":activate_id,"result":{"open_requests":[open_question("srq-nh")]}}),
        );
        activated.await.unwrap().unwrap();
        let (replayed, response) = next_server_request(&mut events, "srq-nh").await;
        assert!(replayed);
        response.respond(json!({"answer":"ok"})).unwrap();
        assert_eq!(outgoing.recv().await.unwrap()["result"]["answer"], "ok");
    }

    #[tokio::test]
    async fn a_late_answer_cannot_settle_a_question_on_the_next_connection() {
        let (client, _outgoing) = synthetic_connection_with(ClientOptions {
            server_requests: true,
            ..ClientOptions::default()
        });
        let mut events = client.subscribe();
        let question = json!({"jsonrpc":"2.0","id":"reused","method":"clarify.ask","params":{"session_id":"screen"}});
        client.inner.frame(1, question.clone());
        let (_, stale) = next_server_request(&mut events, "reused").await;
        client.inner.disconnect();
        let mut outgoing = reconnected(&client);
        assert!(matches!(stale.respond(json!({"answer":"old"})), Err(ClientError::NotConnected)));
        assert!(outgoing.try_recv().is_err());
        client.inner.frame(2, question);
        let (_, current) = next_server_request(&mut events, "reused").await;
        current.respond(json!({"answer":"current"})).unwrap();
        assert_eq!(outgoing.recv().await.unwrap()["result"]["answer"], "current");
    }

    #[tokio::test]
    async fn a_fresh_connection_clears_answered_server_requests() {
        let (client, mut outgoing) = synthetic_connection_with(ClientOptions {
            server_requests: true,
            ..ClientOptions::default()
        });
        let mut events = client.subscribe();
        client.inner.frame(
            1,
            json!({"jsonrpc":"2.0","id":"srq-live","method":"clarify.ask","params":{"session_id":"screen"}}),
        );
        let (_, response) = next_server_request(&mut events, "srq-live").await;
        response.respond(json!({"answer":"first"})).unwrap();
        assert_eq!(outgoing.recv().await.unwrap()["result"]["answer"], "first");
        client.inner.disconnect();
        let mut outgoing = reconnected(&client);
        client.inner.frame(
            2,
            json!({"jsonrpc":"2.0","id":"srq-live","method":"clarify.ask","params":{"session_id":"screen"}}),
        );
        let (replayed, again) = next_server_request(&mut events, "srq-live").await;
        assert!(!replayed);
        again.respond(json!({"answer":"second"})).unwrap();
        assert_eq!(outgoing.recv().await.unwrap()["result"]["answer"], "second");
    }
}
