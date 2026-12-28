//! One active model provider, configurable over the authenticated gateway.
//!
//! Remote desktops may read the provider and, when authenticated with the
//! deployment token (or as the local owner), replace it. The key is write-only:
//! it is stored in the profile's credential store and never returned.
use super::*;
use mercury_engine::credentials::{EndpointStore, scope_for};
use mercury_engine::models::NativeRoute;
use mercury_engine::ProviderKind;

pub(crate) const ACTIVE: &str = "active";
pub(crate) const ACTIVE_NAME: &str = "Remote provider";
const MAX_URL: usize = 2048;
const MAX_MODEL: usize = 512;

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Source {
    Profile,
    Environment,
}

#[derive(Clone, PartialEq)]
pub(super) struct ProviderState {
    pub config: Config,
    /// The native route saved for the active Go endpoint, if one was chosen.
    pub route: NativeRoute,
    pub source: Source,
}

fn store(root: &Path) -> Result<EndpointStore> {
    EndpointStore::open(&root.join("providers"))
}

/// The saved provider for this profile, if one was configured.
pub(super) fn load(root: &Path) -> Result<Option<(Config, NativeRoute)>> {
    let snapshot = store(root)?.snapshot()?;
    let Some(profile) = snapshot.profiles().into_iter().find(|endpoint| endpoint.id == ACTIVE) else {
        return Ok(None);
    };
    Ok(Some((snapshot.config(ACTIVE)?, profile.native.unwrap_or_default())))
}

/// The provider a fresh gateway boots with: the saved active record when
/// one exists, otherwise the boot (environment/profile) configuration.
/// The saved record wins in every mode, including local ones with no
/// remote listener, so a key saved or explicitly cleared through the key
/// verbs persists across a restart instead of the environment key
/// resurrecting. A cleared record loads here with an empty key, which is
/// what suppresses the environment fallback. Portal/OAuth configs never
/// reach the store (both save paths refuse them), so no saved record can
/// shadow an OAuth sign-in.
pub(super) fn boot_provider(root: &Path, fallback: Config) -> Result<(Config, NativeRoute, Source)> {
    Ok(match load(root)? {
        Some((config, route)) => (config, route, Source::Profile),
        None => {
            // Imported module settings carry their origin alongside the key.
            // A second profile read here could observe a different selection.
            let imported = fallback.cliproxyapi.as_ref().and_then(|options| options.imported.as_ref());
            let source = if imported.is_some() { Source::Profile } else { Source::Environment };
            (fallback, NativeRoute::default(), source)
        }
    })
}

/// Shared wording for the provider-change busy refusal, so `provider.set`
/// and the model key verbs refuse with identical semantics.
pub(super) const BUSY_MESSAGE: &str =
    "provider_busy: wait for active turns or scheduled work to finish";

/// Whether changing the active provider's credential now would strand
/// work on the old endpoint: a running turn, a non-terminal receipt in a
/// loaded session, a scheduler claim, or, for sessions not loaded here, a
/// persisted non-terminal receipt or a queued prompt. Callers hold the
/// sessions (and, where they also write, the admissions) lock, matching
/// the order `apply` has always used.
pub(super) fn provider_busy(
    shared: &Shared,
    sessions: &HashMap<String, Arc<LiveSession>>,
) -> std::result::Result<bool, Error> {
    let busy = sessions.values().any(|session| {
        let view = lock(&session.view);
        view.running
            || view
                .authority
                .receipts
                .iter()
                .any(|receipt| receipt.status != "terminal")
    });
    if busy
        || !shared
            .scheduler
            .gateway_claims()
            .map_err(internal)?
            .is_empty()
    {
        return Ok(true);
    }
    // A session that is not loaded here still owns committed work. Inspect its
    // persisted authority and legacy queue so a parked receipt cannot be
    // stranded on the old endpoint.
    for summary in shared.library.authority_sessions().map_err(internal)? {
        if sessions.contains_key(&summary.id) {
            continue;
        }
        let (_, authority) =
            mercury_engine::read_conversation(&summary.directory).map_err(internal)?;
        let pending = authority.unwrap_or_default()["receipts"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|receipt| receipt["status"] != "terminal");
        if pending {
            return Ok(true);
        }
        if let Ok(file) = std::fs::File::open(summary.directory.join("queued-prompts.json")) {
            let queue: Value = serde_json::from_reader(file).map_err(internal)?;
            let queued = !queue["entries"].as_array().is_none_or(Vec::is_empty)
                || !queue["in_flight"].is_null();
            if queued {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn value(shared: &Shared) -> Value {
    let state = lock(&shared.provider);
    json!({
        "base_url": state.config.base_url,
        "model": state.config.model,
        "has_key": !state.config.api_key.is_empty(),
        "kind": state.config.kind,
        "protocol": state.route.protocol,
        "api_base_url": state.route.base_url,
        "reasoning_field": state.route.reasoning_field,
        "reasoning_efforts": state.route.reasoning_efforts,
        "zdr": state.config.commandcode_env_zdr.unwrap_or(state.route.zdr),
        "source": state.source,
    })
}

#[derive(Debug)]
pub(super) enum Error {
    Invalid(String),
    Busy(String),
    Internal(String),
}
impl From<Error> for RpcError {
    fn from(error: Error) -> Self {
        match error {
            Error::Invalid(message) => RpcError::invalid(message),
            Error::Busy(message) => RpcError::new(4001, "provider_busy", message),
            Error::Internal(message) => RpcError::internal(message),
        }
    }
}

fn invalid(error: impl std::fmt::Display) -> Error {
    Error::Invalid(error.to_string())
}

fn internal(error: impl std::fmt::Display) -> Error {
    Error::Internal(error.to_string())
}

pub(super) fn get(shared: &Shared) -> Value {
    value(shared)
}

/// The rolling, weekly, and monthly OpenCode Go usage meters.
pub(super) async fn usage(shared: &Shared) -> RpcResult {
    let config = shared.provider();
    if !config.kind.is_opencode_go() {
        return Err(RpcError::invalid("OpenCode Go usage is only available for the OpenCode Go provider"));
    }
    let usage = mercury_engine::models::opencode_go_usage(config).await
        .map_err(|error| RpcError::invalid(format!("OpenCode Go usage unavailable: {error:#}")))?;
    serde_json::to_value(usage).map_err(|error| RpcError::internal(error.to_string()))
}

#[derive(Deserialize)]
pub(super) struct Configure {
    #[serde(default)]
    base_url: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    api_key: Option<String>,
    #[serde(default)]
    kind: ProviderKind,
    /// The native protocol chosen for the selected Go model. Absent or null clears it.
    #[serde(default)]
    protocol: Option<String>,
    /// The catalog's native base URL for that protocol. Absent clears it.
    #[serde(default)]
    api_base_url: Option<String>,
    /// The catalog's reasoning field for that protocol. Absent clears it.
    #[serde(default)]
    reasoning_field: Option<String>,
    /// The catalog's reasoning efforts for the selected model. Absent clears them.
    #[serde(default)]
    reasoning_efforts: Vec<String>,
    /// Command Code Zero Data Retention. `None` (absent) keeps a new endpoint's default (on);
    /// an explicit value overrides.
    #[serde(default)]
    zdr: Option<bool>,
}

fn optional_text(value: Option<String>) -> Option<String> {
    value.map(|value| value.trim().to_owned()).filter(|value| !value.is_empty())
}

pub(super) async fn set(shared: &Shared, params: &Value) -> RpcResult {
    let body = serde_json::from_value::<Configure>(params.clone())
        .map_err(|error| RpcError::invalid(format!("Invalid provider settings: {error}")))?;
    apply(shared, body).await?;
    Ok(value(shared))
}

async fn apply(shared: &Shared, body: Configure) -> std::result::Result<(), Error> {
    if body.base_url.trim().len() > MAX_URL {
        return Err(invalid("Enter a provider base URL up to 2048 characters"));
    }
    if !matches!(body.kind, ProviderKind::Auto | ProviderKind::OpenCodeGo | ProviderKind::CommandCode | ProviderKind::Plugin(_)) {
        return Err(invalid("This provider kind cannot be configured remotely"));
    }
    let base_url = scope_for(body.base_url.trim(), body.kind).map_err(invalid)?;
    let model = body.model.trim().to_owned();
    if model.is_empty() || model.len() > MAX_MODEL {
        return Err(invalid("Enter a model ID up to 512 characters"));
    }
    let supplied = body.api_key.unwrap_or_default().trim().to_owned();
    if supplied.len() > 4096 {
        return Err(invalid("Enter an API key up to 4096 characters"));
    }
    let protocol = optional_text(body.protocol);
    if protocol.is_some() && !body.kind.uses_catalog_route() {
        return Err(invalid("Unsupported provider protocol"));
    }
    let protocol = body.kind.uses_catalog_route().then_some(protocol).flatten();
    let route = body.kind.uses_catalog_route().then(|| NativeRoute {
        protocol,
        base_url: optional_text(body.api_base_url),
        reasoning_field: optional_text(body.reasoning_field),
        reasoning_efforts: body.reasoning_efforts,
        zdr: body.zdr.unwrap_or(true),
    }).unwrap_or_default();
    // An explicit ZDR choice only applies to Command Code; other kinds stay at the default.
    let route = if body.kind.is_commandcode() { route } else { NativeRoute { zdr: true, ..route } };
    route.validate().map_err(invalid)?;
    let sessions = shared.sessions.lock().await;
    let _admissions = lock(&shared.admissions);
    let current = shared.provider();
    let same_endpoint = body.kind == current.kind
        && Some(base_url.clone()) == scope_for(&current.base_url, current.kind).ok();
    let api_key = if supplied.is_empty() {
        if same_endpoint {
            current.api_key.clone()
        } else if current.api_key.is_empty() {
            String::new()
        } else {
            return Err(invalid("Enter the API key for the new endpoint"));
        }
    } else {
        supplied
    };
    let config = Config {
        base_url,
        model,
        api_key,
        kind: body.kind,
        ..if same_endpoint { current } else { Config::default() }
    };
    config.validate().map_err(invalid)?;

    if provider_busy(shared, &sessions)? {
        return Err(Error::Busy(BUSY_MESSAGE.into()));
    }

    let vault = store(shared.library.root()).map_err(invalid)?;
    vault.save_with_route(ACTIVE, ACTIVE_NAME, &config, &route).map_err(invalid)?;
    let (old, _, catalog_changed) = shared.replace_provider(config.clone(), route.clone(), Source::Profile);
    for session in sessions.values() {
        // Match the lock order used by info(): settings, config, view.
        let mut settings = lock(&session.settings);
        let mut session_config = lock(&session.config);
        let view = lock(&session.view);
        if view.running {
            continue;
        }
        if let Some(endpoint) = &settings.model_endpoint {
            if endpoint.id.is_none() && endpoint.load(shared.library.root(), &config).is_err() {
                *session_config = super::provider_catalog::changed_provider(session_config.model.clone());
            }
            continue;
        }
        if settings
            .model
            .as_deref()
            .is_none_or(|model| model == old.model)
        {
            settings.model = Some(config.model.clone());
        }
        if config.kind.uses_catalog_route() {
            // Every remaining session follows the gateway-wide provider (a per-session endpoint
            // was skipped above), so it takes the new route exactly, including clearing it.
            settings.generation_options.set_native_route(&route);
        } else {
            settings.generation_options.set_native_route(&NativeRoute::default());
        }
        *session_config = Config {
            model: settings
                .model
                .clone()
                .unwrap_or_else(|| config.model.clone()),
            ..config.clone()
        };
        if let Err(error) = settings.save(&session.dir) {
            eprintln!("Could not save the updated session provider: {error:#}");
        }
    }
    if catalog_changed {
        shared.announce_catalog_change();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(base_url: &str, model: &str, api_key: &str) -> Config {
        Config {
            base_url: base_url.into(),
            model: model.into(),
            api_key: api_key.into(),
            ..Default::default()
        }
    }

    fn gateway_config(root: &Path) -> GatewayConfig {
        fs::write(
            root.join("config.yaml"),
            "dashboard:\n  session_token_auth:\n    enabled: false\n",
        )
        .unwrap();
        let mut config = GatewayConfig::new(
            root,
            config("http://127.0.0.1:1/v1", "first-model", "first-key"),
        );
        config.allow_remote = true;
        config
    }

    fn body(base_url: &str, model: &str, api_key: Option<&str>) -> Configure {
        Configure {
            base_url: base_url.into(),
            model: model.into(),
            api_key: api_key.map(str::to_owned),
            kind: ProviderKind::Auto,
            protocol: None,
            api_base_url: None,
            reasoning_field: None,
            reasoning_efforts: Vec::new(),
            zdr: None,
        }
    }

    fn assert_busy(error: Error) {
        match error {
            Error::Busy(message) => assert!(message.contains("provider_busy")),
            _ => panic!("expected provider_busy"),
        }
    }

    #[tokio::test]
    async fn provider_writes_require_the_provider_admin_scope() {
        let dir = tempfile::tempdir().unwrap();
        let gateway = Gateway::start(gateway_config(dir.path())).await.unwrap();
        let viewer = Peer {
            id: "viewer".into(),
            events: Arc::default(),
            stop: CancellationToken::new(),
            canonical: true,
            local_native: false,
            provider_admin: false,
            verified_identity: None,
            member: None,
            principal: None,
            allow_unattached: false,
        };

        let read = gateway
            .shared
            .dispatch("provider.get", &json!({}), &viewer)
            .await
            .unwrap();
        assert_eq!(read["model"], "first-model");

        let error = gateway
            .shared
            .dispatch(
                "provider.set",
                &json!({
                    "base_url": "https://api.openai.com/v1",
                    "model": "second-model",
                    "api_key": "second-key",
                }),
                &viewer,
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, 4403);
        assert_eq!(error.data["reason"], "permission_denied");
        assert_eq!(gateway.shared.provider().model, "first-model");
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn provider_selection_persists_across_a_remote_restart() {
        let dir = tempfile::tempdir().unwrap();
        let gateway = Gateway::start(gateway_config(dir.path())).await.unwrap();
        assert_eq!(gateway.shared.provider().model, "first-model");

        apply(
            &gateway.shared,
            body(
                "https://api.openai.com/v1",
                "second-model",
                Some("second-key"),
            ),
        )
        .await
        .unwrap();
        let shown = value(&gateway.shared);
        assert_eq!(shown["base_url"], "https://api.openai.com/v1");
        assert_eq!(shown["model"], "second-model");
        assert_eq!(shown["has_key"], true);
        assert_eq!(shown["source"], "profile");
        assert!(!shown.to_string().contains("second-key"));

        gateway.shutdown().await.unwrap();

        let gateway = Gateway::start(gateway_config(dir.path())).await.unwrap();
        let provider = gateway.shared.provider();
        assert_eq!(provider.base_url, "https://api.openai.com/v1");
        assert_eq!(provider.model, "second-model");
        assert_eq!(provider.api_key, "second-key");
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn model_provider_persists_the_registered_route_without_echoing_the_key() {
        use mercury_engine::model_provider::{ModelProvider, Wire, register};
        static FIXTURE: ModelProvider = ModelProvider {
            id: "gateway-model-fixture",
            name: "Gateway fixture",
            base_url: "http://127.0.0.1:1/v1",
            key_env: "GATEWAY_FIXTURE_API_KEY",
            wire: Wire::Messages,
            accepts_key: |key| key == "plugin-private-key",
        };
        let kind = register(&FIXTURE).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let gateway = Gateway::start(gateway_config(dir.path())).await.unwrap();
        let request = |url, key| Configure { kind, ..body(url, "chosen", key) };
        assert!(apply(&gateway.shared, request(FIXTURE.base_url, None)).await.is_err());
        assert!(apply(&gateway.shared, request("https://example.test/v1", Some("plugin-private-key"))).await.is_err());
        apply(&gateway.shared, request(FIXTURE.base_url, Some("plugin-private-key"))).await.unwrap();
        let shown = value(&gateway.shared);
        assert_eq!(shown["kind"], FIXTURE.id);
        assert!(!shown.to_string().contains("plugin-private-key"));
        gateway.shutdown().await.unwrap();
        let gateway = Gateway::start(gateway_config(dir.path())).await.unwrap();
        let provider = gateway.shared.provider();
        assert_eq!(provider.kind, kind);
        assert_eq!(provider.model, "chosen");
        assert_eq!(provider.api_key, "plugin-private-key");
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn opencode_go_kind_survives_a_remote_restart() {
        let dir = tempfile::tempdir().unwrap();
        let gateway = Gateway::start(gateway_config(dir.path())).await.unwrap();
        apply(
            &gateway.shared,
            Configure {
                base_url: mercury_engine::OPENCODE_GO.into(),
                model: "kimi-k3".into(),
                api_key: Some("go-fixture-key".into()),
                kind: ProviderKind::OpenCodeGo,
                protocol: Some("responses".into()),
                api_base_url: Some("https://opencode.ai/inference/go/openai/v1".into()),
                reasoning_field: Some("reasoning_content".into()),
                reasoning_efforts: vec!["low".into(), "high".into()],
                zdr: None,
            },
        )
        .await
        .unwrap();
        let shown = value(&gateway.shared);
        assert_eq!(shown["base_url"], mercury_engine::OPENCODE_GO);
        assert_eq!(shown["kind"], "opencode_go");
        assert_eq!(shown["protocol"], "responses");
        assert_eq!(shown["api_base_url"], "https://opencode.ai/inference/go/openai/v1");
        assert_eq!(shown["reasoning_field"], "reasoning_content");
        assert_eq!(shown["reasoning_efforts"], json!(["low", "high"]));
        assert!(!shown.to_string().contains("go-fixture-key"));
        gateway.shutdown().await.unwrap();

        let gateway = Gateway::start(gateway_config(dir.path())).await.unwrap();
        let provider = gateway.shared.provider();
        assert_eq!(provider.kind, ProviderKind::OpenCodeGo);
        assert_eq!(provider.base_url, mercury_engine::OPENCODE_GO);
        assert_eq!(provider.model, "kimi-k3");
        assert_eq!(provider.api_key, "go-fixture-key");
        assert_eq!(gateway.shared.provider_protocol().as_deref(), Some("responses"));
        assert_eq!(gateway.shared.provider_route().base_url.as_deref(), Some("https://opencode.ai/inference/go/openai/v1"));
        assert_eq!(gateway.shared.provider_route().reasoning_field.as_deref(), Some("reasoning_content"));
        assert_eq!(gateway.shared.provider_route().reasoning_efforts, ["low", "high"]);
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_new_go_session_inherits_the_whole_saved_route() {
        let dir = tempfile::tempdir().unwrap();
        let gateway = Gateway::start(gateway_config(dir.path())).await.unwrap();
        apply(&gateway.shared, Configure {
            base_url: mercury_engine::OPENCODE_GO.into(),
            model: "claude-sonnet-5-5".into(),
            api_key: Some("go-fixture-key".into()),
            kind: ProviderKind::OpenCodeGo,
            protocol: Some("messages".into()),
            api_base_url: Some("https://opencode.ai/inference/go/anthropic/v1".into()),
            reasoning_field: Some("reasoning_content".into()),
            reasoning_efforts: vec!["low".into(), "high".into()],
            zdr: None,
        }).await.unwrap();
        // The session is created after the provider: it has no options of its own.
        let summary = gateway.shared.library.create_session(None, None).unwrap();
        let session = gateway.shared.session(&summary.id).await.unwrap();
        {
            let settings = lock(&session.settings);
            assert_eq!(settings.generation_options.api_protocol.as_deref(), Some("messages"));
            assert_eq!(settings.generation_options.api_base_url.as_deref(),
                Some("https://opencode.ai/inference/go/anthropic/v1"));
            assert_eq!(settings.generation_options.reasoning_field.as_deref(), Some("reasoning_content"));
            assert_eq!(settings.generation_options.reasoning_efforts, ["low", "high"]);
        }
        drop(session);
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn an_idle_open_go_session_takes_protocol_and_route_updates() {
        let dir = tempfile::tempdir().unwrap();
        let gateway = Gateway::start(gateway_config(dir.path())).await.unwrap();
        let summary = gateway.shared.library.create_session(None, None).unwrap();
        let session = gateway.shared.session(&summary.id).await.unwrap();
        assert_eq!(
            lock(&session.settings).generation_options.api_protocol,
            None
        );

        let go = |protocol: &str, base: &str| Configure {
            base_url: mercury_engine::OPENCODE_GO.into(),
            model: "kimi-k3".into(),
            api_key: Some("go-fixture-key".into()),
            kind: ProviderKind::OpenCodeGo,
            protocol: Some(protocol.into()),
            api_base_url: Some(base.into()),
            reasoning_field: Some("reasoning_content".into()),
            reasoning_efforts: vec!["low".into(), "high".into()],
            zdr: None,
        };
        apply(&gateway.shared, go("messages", "https://opencode.ai/inference/go/anthropic/v1")).await.unwrap();
        {
            let settings = lock(&session.settings);
            assert_eq!(settings.generation_options.api_protocol.as_deref(), Some("messages"));
            assert_eq!(
                settings.generation_options.api_base_url.as_deref(),
                Some("https://opencode.ai/inference/go/anthropic/v1")
            );
            assert_eq!(settings.generation_options.reasoning_field.as_deref(), Some("reasoning_content"));
            assert_eq!(settings.generation_options.reasoning_efforts, ["low", "high"]);
        }

        // The same already-open idle session follows a later protocol change.
        apply(&gateway.shared, go("responses", "https://opencode.ai/inference/go/openai/v1")).await.unwrap();
        {
            let settings = lock(&session.settings);
            assert_eq!(settings.generation_options.api_protocol.as_deref(), Some("responses"));
            assert_eq!(
                settings.generation_options.api_base_url.as_deref(),
                Some("https://opencode.ai/inference/go/openai/v1")
            );
        }
        drop(session);
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn opencode_go_usage_is_exposed_over_the_gateway() {
        use axum::{Json, Router, http::HeaderMap, routing::get};
        let app = Router::new().route("/v1/usage", get(|headers: HeaderMap| async move {
            assert_eq!(headers["authorization"], "Bearer go-fixture-key");
            Json(json!({"usage":{
                "rolling":{"status":"ok","percent":30,"resetsAt":"2026-11-21T15:00:00.000Z"},
                "weekly":{"status":"rate-limited","percent":100,"resetsAt":"2026-11-23T00:00:00.000Z"},
                "monthly":{"status":"ok","percent":50,"resetsAt":"2026-12-01T00:00:00.000Z"}
            }}))
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let gateway = Gateway::start(gateway_config(dir.path())).await.unwrap();
        apply(
            &gateway.shared,
            Configure {
                base_url: format!("http://{address}"),
                model: "kimi-k3".into(),
                api_key: Some("go-fixture-key".into()),
                kind: ProviderKind::OpenCodeGo,
                protocol: None,
                api_base_url: None,
                reasoning_field: None,
                reasoning_efforts: Vec::new(),
                zdr: None,
            },
        )
        .await
        .unwrap();
        let usage = usage(&gateway.shared).await.unwrap();
        assert_eq!(usage["rolling"]["percent"], 30.0);
        assert_eq!(usage["weekly"]["status"], "rate-limited");
        assert_eq!(usage["monthly"]["resetsAt"], "2026-12-01T00:00:00.000Z");
        gateway.shutdown().await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn a_model_edit_keeps_the_saved_key_but_a_new_endpoint_requires_one() {
        let dir = tempfile::tempdir().unwrap();
        let gateway = Gateway::start(gateway_config(dir.path())).await.unwrap();

        let new_endpoint = apply(
            &gateway.shared,
            body("https://openrouter.ai/api/v1", "new-model", None),
        )
        .await
        .unwrap_err();
        assert!(matches!(new_endpoint, Error::Invalid(_)));

        apply(
            &gateway.shared,
            body("http://127.0.0.1:1/v1", "next-model", None),
        )
        .await
        .unwrap();
        let provider = gateway.shared.provider();
        assert_eq!(provider.model, "next-model");
        assert_eq!(provider.api_key, "first-key");
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_stored_non_terminal_receipt_blocks_the_change_while_the_session_is_not_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let gateway = Gateway::start(gateway_config(dir.path())).await.unwrap();
        let summary = gateway.shared.library.create_session(None, None).unwrap();
        let receipt = |status: &str| {
            json!({
                "version":1, "generation":1,
                "receipts":[{
                    "id":"stored-receipt", "input_id":null, "text":"later",
                    "attachments":[], "model":"first-model", "options":{},
                    "sequence":0, "generation":0, "status":status,
                    "outcome":null, "result":null, "turn_index":null, "admitted_ns":1
                }]
            })
        };
        let (writer, _history) =
            mercury_engine::ConversationWriter::open(&summary.directory).unwrap();
        writer.commit(None, &receipt("queued")).unwrap();
        drop(writer);

        let busy = apply(
            &gateway.shared,
            body(
                "https://api.openai.com/v1",
                "second-model",
                Some("second-key"),
            ),
        )
        .await
        .unwrap_err();
        assert_busy(busy);

        let (writer, _history) =
            mercury_engine::ConversationWriter::open(&summary.directory).unwrap();
        writer.commit(None, &receipt("terminal")).unwrap();
        drop(writer);
        apply(
            &gateway.shared,
            body(
                "https://api.openai.com/v1",
                "second-model",
                Some("second-key"),
            ),
        )
        .await
        .unwrap();
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_stored_queued_prompt_blocks_the_change_while_the_session_is_not_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let gateway = Gateway::start(gateway_config(dir.path())).await.unwrap();
        let summary = gateway.shared.library.create_session(None, None).unwrap();
        assert!(
            !gateway
                .shared
                .sessions
                .lock()
                .await
                .contains_key(&summary.id)
        );
        let queue = summary.directory.join("queued-prompts.json");
        fs::write(
            &queue,
            serde_json::to_vec(&json!({
                "entries":[{"id":1,"text":"later","attachments":[]}],
                "in_flight":null
            }))
            .unwrap(),
        )
        .unwrap();

        let busy = apply(
            &gateway.shared,
            body(
                "https://api.openai.com/v1",
                "second-model",
                Some("second-key"),
            ),
        )
        .await
        .unwrap_err();
        assert_busy(busy);
        assert_eq!(gateway.shared.provider().model, "first-model");

        fs::write(&queue, br#"{"entries":[],"in_flight":null}"#).unwrap();
        apply(
            &gateway.shared,
            body(
                "https://api.openai.com/v1",
                "second-model",
                Some("second-key"),
            ),
        )
        .await
        .unwrap();
        assert_eq!(gateway.shared.provider().model, "second-model");
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_running_turn_refuses_the_change_and_idle_sessions_take_the_new_provider() {
        let dir = tempfile::tempdir().unwrap();
        let gateway = Gateway::start(gateway_config(dir.path())).await.unwrap();
        let summary = gateway.shared.library.create_session(None, None).unwrap();
        let session = gateway.shared.session(&summary.id).await.unwrap();

        lock(&session.view).running = true;
        let admin = Peer {
            id: "provider-admin".into(),
            events: Arc::default(),
            stop: CancellationToken::new(),
            canonical: true,
            local_native: true,
            provider_admin: true,
            verified_identity: None,
            member: None,
            principal: None,
            allow_unattached: false,
        };
        let rpc_busy = gateway
            .shared
            .dispatch(
                "provider.set",
                &json!({
                    "base_url": "https://api.openai.com/v1",
                    "model": "second-model",
                    "api_key": "second-key",
                }),
                &admin,
            )
            .await
            .unwrap_err();
        assert_eq!(rpc_busy.code, 4001);
        assert_eq!(rpc_busy.data["reason"], "provider_busy");
        let busy = apply(
            &gateway.shared,
            body(
                "https://api.openai.com/v1",
                "second-model",
                Some("second-key"),
            ),
        )
        .await
        .unwrap_err();
        assert_busy(busy);
        assert_eq!(gateway.shared.provider().model, "first-model");

        lock(&session.view).running = false;
        apply(
            &gateway.shared,
            body(
                "https://api.openai.com/v1",
                "second-model",
                Some("second-key"),
            ),
        )
        .await
        .unwrap();
        let config = lock(&session.config).clone();
        assert_eq!(config.base_url, "https://api.openai.com/v1");
        assert_eq!(config.model, "second-model");
        assert_eq!(config.api_key, "second-key");
        assert_eq!(
            lock(&session.settings).model.as_deref(),
            Some("second-model")
        );

        drop(session);
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn model_key_verbs_share_the_provider_busy_gate_with_apply() {
        let dir = tempfile::tempdir().unwrap();
        let gateway = Gateway::start(gateway_config(dir.path())).await.unwrap();
        let summary = gateway.shared.library.create_session(None, None).unwrap();
        let session = gateway.shared.session(&summary.id).await.unwrap();
        // A saved non-active endpoint, whose key verbs are not gated.
        {
            let vault = store(dir.path()).unwrap();
            let endpoint = config("https://example.test/v1", "endpoint-model", "endpoint-old-key");
            vault.save(Some("saved-endpoint"), "Saved Endpoint", &endpoint).unwrap();
        }

        lock(&session.view).running = true;
        // provider.set (apply) refuses while busy ...
        assert_busy(
            apply(
                &gateway.shared,
                body("https://api.openai.com/v1", "second-model", Some("second-key")),
            )
            .await
            .unwrap_err(),
        );
        // ... and both active-provider key verbs refuse with the same code,
        // the same reason, and no write.
        for refused in [
            gateway
                .shared
                .model_save_key(&json!({"slug": "current", "api_key": "second-key"}))
                .await
                .unwrap_err(),
            gateway
                .shared
                .model_disconnect(&json!({"slug": "current"}))
                .await
                .unwrap_err(),
        ] {
            assert_eq!(refused.code, 4001);
            assert_eq!(refused.data["reason"], "provider_busy");
            assert!(!refused.value().to_string().contains("second-key"));
        }
        assert_eq!(gateway.shared.provider().api_key, "first-key");
        // An endpoint-targeted save needs no gate and lands while busy.
        let saved = gateway
            .shared
            .model_save_key(&json!({"slug": "saved-endpoint", "api_key": "endpoint-new-key"}))
            .await
            .unwrap();
        assert_eq!(saved["provider"]["slug"], "saved-endpoint");

        lock(&session.view).running = false;
        gateway
            .shared
            .model_save_key(&json!({"slug": "current", "api_key": "second-key"}))
            .await
            .unwrap();
        assert_eq!(gateway.shared.provider().api_key, "second-key");

        drop(session);
        gateway.shutdown().await.unwrap();
    }
}
