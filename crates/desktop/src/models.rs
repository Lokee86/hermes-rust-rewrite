//! Native model/account flows from stock0284ce17 model-picker and model settings.
use crate::i18n::tr;
use crate::appearance::text;
use super::{Config, Mercury, Message, Preferences, Screen, Session, connections, focus_order, remote, settings, ui};
use mercury_engine::{
    CLIPROXYAPI, OPENCODE_GO, ProviderKind,
    credentials::{EndpointProfile, EndpointStore, scope_for},
    models::{GenerationOptions, Model, provider_group_label},
    portal,
};
use iced::{
    Alignment, Border, Element, Fill, Length, Task,
    widget::{Space, button, column, container, responsive, row, scrollable, text_input, toggler},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    hash::{Hash, Hasher},
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub(super) mod cliproxyapi;
pub(super) mod fallbacks;

#[cfg(test)]
mod image_tests;
#[cfg(test)]
mod persistent_tests;

#[derive(Clone)]
pub(super) enum Action {
    Open,
    CapturedFocus(&'static str, bool),
    Close,
    Query(String),
    Refresh,
    /// A gateway reported that the selected profile's model catalog was replaced. The key names
    /// the route it arrived on, so an event for another machine, endpoint or profile is ignored.
    CatalogChanged(String),
    Loaded(CatalogRequest, Result<(String, Vec<Model>), String>),
    Select(String, Option<String>),
    CliproxyApi(cliproxyapi::Action),
    Fallback(fallbacks::Action),
    Preset(Preset),
    Name(String),
    SaveEndpoint,
    UseEndpoint(String),
    RemoveEndpoint(String),
    ApplyProvider(bool),
    Disconnect,
    Disconnected(Result<(), String>),
    Temperature(String),
    MaxOutput(String),
    Reasoning(String),
    SaveOptions,
    ResetOptions,
    ToggleZdr,
    RefreshUsage,
    UsageApplied(UsageRequest, Result<serde_json::Value, String>),
    UsageLoaded(UsageRequest, Result<mercury_engine::models::GoUsage, String>),
    ProviderPushed(Result<serde_json::Value, String>),
}
impl std::fmt::Debug for Action {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProviderAction")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Preset {
    Plugin(mercury_engine::model_provider::PluginId),
    Nous,
    OpenRouter,
    OpenAi,
    Anthropic,
    GoogleAiStudio,
    MartLlm,
    HaryAi,
    TrustedRouter,
    OpenCodeGo,
    CommandCode,
    /// An endpoint the user describes from scratch: no name and no address to delete first.
    Custom,
    Ollama,
    LmStudio,
    LlamaCpp,
    Vllm,
    CliProxyApi,
}
impl Preset {
    pub fn name(self) -> &'static str {
        match self {
            Self::Plugin(id) => id.provider().name,
            Self::Nous => "Nous Portal",
            Self::OpenRouter => "OpenRouter",
            Self::OpenAi => "OpenAI",
            Self::Anthropic => "Anthropic",
            Self::GoogleAiStudio => "Google AI Studio",
            Self::MartLlm => "MartLLM",
            Self::HaryAi => "HaryAI",
            Self::TrustedRouter => "TrustedRouter",
            Self::OpenCodeGo => "OpenCode Go",
            Self::CommandCode => "Command Code",
            Self::Custom => "",
            Self::Ollama => "Ollama",
            Self::LmStudio => "LM Studio",
            Self::LlamaCpp => "llama.cpp",
            Self::Vllm => "vLLM",
            Self::CliProxyApi => "CLIProxyAPI",
        }
    }
    /// The settings page a preset is set up on. Servers the user runs or names belong to Custom
    /// Endpoints, and a vendor that only needs a key belongs to API keys.
    fn page(self) -> settings::View {
        match self {
            Self::Nous => settings::View::Accounts,
            Self::Custom | Self::Ollama | Self::LmStudio | Self::LlamaCpp | Self::Vllm | Self::CliProxyApi => settings::View::CustomEndpoints,
            Self::Plugin(_) | Self::OpenRouter | Self::OpenAi | Self::Anthropic | Self::GoogleAiStudio | Self::MartLlm | Self::HaryAi | Self::TrustedRouter | Self::OpenCodeGo | Self::CommandCode => settings::View::ApiKeys,
        }
    }
    fn kind(self) -> ProviderKind {
        match self {
            Self::Plugin(id) => ProviderKind::Plugin(id),
            Self::CliProxyApi => ProviderKind::CliProxyApi,
            Self::OpenCodeGo => ProviderKind::OpenCodeGo,
            Self::CommandCode => ProviderKind::CommandCode,
            _ => ProviderKind::Auto,
        }
    }
    fn base(self) -> &'static str {
        match self {
            Self::Plugin(id) => id.provider().base_url,
            Self::Nous => portal::INFERENCE,
            Self::OpenRouter => mercury_engine::OPENROUTER,
            Self::OpenAi => mercury_engine::OPENAI,
            Self::Anthropic => mercury_engine::ANTHROPIC,
            Self::GoogleAiStudio => mercury_engine::GOOGLE_AI_STUDIO,
            Self::MartLlm => mercury_engine::MARTLLM,
            Self::HaryAi => mercury_engine::HARYAI,
            Self::TrustedRouter => mercury_engine::TRUSTEDROUTER,
            Self::OpenCodeGo => OPENCODE_GO,
            Self::CommandCode => mercury_engine::COMMANDCODE,
            Self::Custom => "",
            // Each local server's documented default address for its OpenAI-compatible API.
            Self::Ollama => "http://localhost:11434/v1",
            Self::LmStudio => "http://localhost:1234/v1",
            Self::LlamaCpp => "http://localhost:8080/v1",
            Self::Vllm => "http://localhost:8000/v1",
            Self::CliProxyApi => CLIPROXYAPI,
        }
    }
}

#[derive(Serialize, Deserialize, Default)]
struct SavedOptions {
    #[serde(default)]
    entries: Vec<OptionEntry>,
}
#[derive(Serialize, Deserialize)]
struct OptionEntry {
    scope: String,
    model: String,
    #[serde(default, skip_serializing_if = "ProviderKind::is_auto")]
    kind: ProviderKind,
    options: GenerationOptions,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    endpoint: Option<String>,
}

/// A cached model list is revalidated on the next open once it is this old, so a reopened
/// picker shows the last list at once and then quietly asks the owner for a newer one.
const CATALOG_FRESH_FOR: Duration = Duration::from_secs(300);
/// A failed refresh waits this long before another open asks the owner again: an offline
/// provider must not be dialled once per open.
const CATALOG_RETRY_AFTER: Duration = Duration::from_secs(300);

fn catalog_is_stale(loaded: Option<Instant>, now: Instant) -> bool {
    loaded.is_none_or(|at| now.saturating_duration_since(at) >= CATALOG_FRESH_FOR)
}

fn catalog_backoff_active(retry_at: Option<Instant>, now: Instant) -> bool {
    retry_at.is_some_and(|at| now < at)
}

/// The identity a catalog reply belongs to: the profile, provider, endpoint and credential that
/// asked for it. A reply carrying another owner's key is a late answer to someone else's request.
fn catalog_key(profile: Option<&Path>, endpoint: Option<&str>, config: &Config) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    profile.hash(&mut hasher);
    config.kind.as_str().hash(&mut hasher);
    config.base_url.hash(&mut hasher);
    config.api_key.hash(&mut hasher);
    endpoint.hash(&mut hasher);
    hasher.finish()
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct UsageRequest {
    id: uuid::Uuid,
    owner: u64,
    mode: connections::Mode,
    gateway: Option<String>,
}

impl UsageRequest {
    fn matches(&self, app: &Mercury) -> bool {
        self.owner == app.catalog_owner() && self.mode == app.connections.config.mode
            && self.gateway == app.chat.route_key()
    }
}

/// One catalog request, kept with the reply so a late answer can be matched to the owner that
/// asked for it instead of replacing a newer list.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct CatalogRequest {
    /// Bumped for every request; an older generation is a superseded answer.
    pub generation: u64,
    /// The provider scope the request was issued for.
    pub scope: String,
    /// Profile, provider, endpoint and credential that own the answer.
    pub owner: u64,
}

pub(super) struct State {
    usage_request: Option<UsageRequest>,
    usage_apply: Option<UsageRequest>,
    pub picker: bool,
    pub return_focus: Option<&'static str>,
    pub query: String,
    pub catalog: Vec<Model>,
    pub loading: bool,
    pub error: Option<String>,
    pub endpoints: Vec<EndpointProfile>,
    pub endpoint_name: String,
    pub cliproxyapi_group: cliproxyapi::GroupDraft,
    pub fallback: fallbacks::Draft,
    pub selected_endpoint: Option<String>,
    pub temperature: String,
    pub max_output: String,
    pub reasoning: String,
    pub options: GenerationOptions,
    pub usage: Option<mercury_engine::models::GoUsage>,
    pub usage_loading: bool,
    pub usage_error: Option<String>,
    pub disconnecting: bool,
    generation: u64,
    catalog_scope: Option<String>,
    catalog_endpoint: Option<String>,
    /// When the cached list was last confirmed by its owner; `None` means unknown or stale.
    catalog_at: Option<Instant>,
    /// A failed refresh waits until this instant before another open asks the owner again.
    catalog_retry_at: Option<Instant>,
    /// A catalog notification arrived while a refresh was in flight; one more follows its reply.
    catalog_pending: bool,
    /// Gateway selected when an explicit discovery started.
    catalog_apply_route: Option<remote::Route>,
    /// The in-flight catalog request only tests the endpoint form: its answer fills the list to
    /// choose from and saves nothing.
    catalog_draft: bool,
    /// The provider in use while the endpoint form is open, put back if the form is left unsaved.
    held: Option<ActiveProvider>,
    vault: Option<EndpointStore>,
    dir: Option<PathBuf>,
    saved: SavedOptions,
    options_readable: bool,
}
impl Default for State {
    fn default() -> Self {
        Self {
            picker: false,
            return_focus: None,
            query: String::new(),
            catalog: Vec::new(),
            loading: false,
            error: None,
            endpoints: Vec::new(),
            endpoint_name: String::new(),
            cliproxyapi_group: Default::default(),
            fallback: Default::default(),
            selected_endpoint: None,
            temperature: String::new(),
            max_output: String::new(),
            reasoning: String::new(),
            options: GenerationOptions::default(),
            usage: None,
            usage_loading: false,
            usage_request: None,
            usage_apply: None,
            usage_error: None,
            disconnecting: false,
            generation: 0,
            catalog_scope: None,
            catalog_endpoint: None,
            catalog_at: None,
            catalog_retry_at: None,
            catalog_pending: false,
            catalog_apply_route: None,
            catalog_draft: false,
            held: None,
            vault: None,
            dir: None,
            saved: SavedOptions::default(),
            options_readable: true,
        }
    }
}
/// The saved endpoint a starting session uses for `config`'s URL, filling in its key. The one the
/// last session chose wins over the first URL match, because two saved keys (two accounts) can share
/// one URL.
/// How preferences name a chosen account sign-in, beside saved endpoint IDs.
pub(super) fn account_choice(id: &str) -> String { format!("account:{id}") }

/// The `provider.set` body for a remote gateway. A catalog-routed selection (OpenCode Go,
/// Command Code) carries the whole native route so sessions created without desktop options keep
/// the catalog's base URL and reasoning metadata, not just the protocol.
fn remote_provider_payload(config: &Config, options: &GenerationOptions) -> serde_json::Value {
    let mut body = serde_json::json!({
        "base_url": config.base_url.clone(),
        "model": config.model.clone(),
        "api_key": config.api_key.clone(),
        "kind": config.kind,
    });
    if config.kind.uses_catalog_route() {
        let route = options.native_route();
        if let Some(protocol) = route.protocol {
            body["protocol"] = serde_json::json!(protocol);
        }
        if let Some(base_url) = route.base_url {
            body["api_base_url"] = serde_json::json!(base_url);
        }
        if let Some(reasoning_field) = route.reasoning_field {
            body["reasoning_field"] = serde_json::json!(reasoning_field);
        }
        if !route.reasoning_efforts.is_empty() {
            body["reasoning_efforts"] = serde_json::json!(route.reasoning_efforts);
        }
        if config.kind.is_commandcode() {
            body["zdr"] = serde_json::json!(route.zdr);
        }
    }
    body
}

fn restore_endpoint(vault: &EndpointStore, endpoints: &[EndpointProfile], config: &mut Config, endpoint: Option<&str>)
    -> anyhow::Result<Option<EndpointProfile>> {
    // A chosen account sign-in for this URL keeps authenticating with the account, not with a
    // saved key that happens to share its URL.
    if let Some(id) = endpoint.and_then(|choice| choice.strip_prefix("account:"))
        && mercury_engine::accounts::for_base_url(&config.base_url).is_some_and(|account| account.id == id)
    {
        return Ok(None);
    }
    if config.kind == ProviderKind::CliProxyApi && config.cliproxyapi.is_some() && endpoint.is_none() {
        return Ok(None);
    }
    let wanted = scope_for(&config.base_url, config.kind).ok();
    let matches = |entry: &&EndpointProfile| {
        entry.kind == config.kind && wanted.is_some() && scope_for(&entry.base_url, entry.kind).ok() == wanted
    };
    let profile = endpoint.and_then(|id| endpoints.iter().find(|entry| entry.id == id))
        .filter(matches)
        .or_else(|| endpoints.iter().find(matches))
        .cloned();
    if !portal::is_portal(&config.base_url) && config.api_key.is_empty() && config.cliproxyapi.is_none()
        && let Some(profile) = &profile
    {
        let saved = vault.config(&profile.id)?;
        config.api_key = saved.api_key;
        config.cliproxyapi = saved.cliproxyapi;
    }
    Ok(profile)
}

fn saved_native_route(profile: &EndpointProfile) -> mercury_engine::models::NativeRoute {
    profile.native.clone().unwrap_or_else(|| mercury_engine::models::NativeRoute {
        protocol: profile.protocol.clone(),
        ..Default::default()
    })
}

impl State {
    /// `endpoint` is the saved endpoint the last session chose.
    pub fn open(config: &mut Config, endpoint: Option<&str>) -> Self {
        let mut state = Self::default();
        let result = (|| -> anyhow::Result<()> {
            let dir = Session::default_dir()?.join("providers");
            let vault = EndpointStore::open(&dir)?;
            state.endpoints = vault.list()?;
            if let Some(profile) = restore_endpoint(&vault, &state.endpoints, config, endpoint)? {
                state.endpoint_name = endpoint_display_name(&profile).to_owned();
                state.selected_endpoint = Some(profile.id);
            }
            let options = dir.join("model-options.json");
            match std::fs::read(&options) {
                Ok(bytes) => {
                    anyhow::ensure!(
                        bytes.len() <= 1_048_576,
                        tr("Saved model options are too large")
                    );
                    state.saved = serde_json::from_slice(&bytes)?;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            state.dir = Some(dir);
            state.vault = Some(vault);
            Ok(())
        })();
        if let Err(error) = result {
            state.error = Some(crate::tr_format!("Could not load provider settings: {error}", "无法加载提供商设置：{error}", "無法載入供應商設定：{error}"));
            state.options_readable = false;
        }
        state.restore_catalog(config);
        state.load_options(config);
        if config.kind.uses_catalog_route()
            && let Some(profile) = state.selected_endpoint.as_ref()
                .and_then(|id| state.endpoints.iter().find(|profile| &profile.id == id))
        {
            state.options.fill_native_route(&saved_native_route(profile));
        }
        state
    }
    pub fn current_model<'a>(&'a self, config: &Config) -> Option<std::borrow::Cow<'a, Model>> {
        self.model_for_group(&config.model, self.options.provider_group.as_deref())
    }

    pub(super) fn selected_image_support(&self, config: &Config) -> Option<(String, bool)> {
        let scope = scope_for(&config.base_url, config.kind).ok()?;
        let endpoint = image_endpoint(config)?;
        if self.catalog_scope.as_ref() != Some(&scope)
            || self.catalog_endpoint.as_ref() != Some(&endpoint)
            || self.error.is_some()
            || config.model == portal::AUTO_MODEL
            || self.options.api_base_url.as_deref().is_some_and(|base| {
                scope_for(base, config.kind).ok().as_ref() != Some(&endpoint)
            })
            || config.cliproxyapi.as_deref().is_some_and(|proxy| {
                proxy.billing.is_some() || proxy.imported.is_some()
            })
        {
            return None;
        }
        let mut matches = self.catalog.iter().filter(|model| model.id == config.model);
        let model = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        let support = match self.options.provider_group.as_deref() {
            Some(group) if model.provider_groups.iter().any(|listed| listed == group) => {
                model.group_metadata.get(group)?.supports_vision
            }
            None if !model.group_only && model.provider_groups.is_empty() && model.group_metadata.is_empty() => model.supports_vision,
            _ => None,
        }?;
        Some((endpoint, support))
    }

    pub(super) fn model_for_group(&self, id: &str, group: Option<&str>) -> Option<std::borrow::Cow<'_, Model>> {
        let model = self.catalog.iter().find(|model| model.id == id)?;
        Some(if group.is_some_and(|group| model.group_metadata.contains_key(group)) {
            std::borrow::Cow::Owned(model.clone().for_provider_group(group))
        } else {
            std::borrow::Cow::Borrowed(model)
        })
    }
    pub fn model_label<'a>(&'a self, config: &'a Config) -> &'a str {
        self.catalog.iter().find(|model| model.id == config.model)
            .map(|model| model.name.as_str())
            .unwrap_or(if config.model == portal::AUTO_MODEL {
                tr("Auto")
            } else {
                config.model.rsplit('/').next().unwrap_or(&config.model)
            })
    }
    pub fn reasoning_label(&self, kind: ProviderKind) -> &str {
        let effort = self.options.reasoning_effort.as_deref();
        if kind == ProviderKind::CliProxyApi && effort == Some("ultra") {
            tr("Ultra")
        } else {
            super::reasoning::short(effort.or((kind == ProviderKind::CliProxyApi).then_some("default")))
        }
    }
    fn restore_catalog(&mut self, config: &Config) {
        if let Some(models) = mercury_engine::models::cached_catalog(config) {
            self.catalog = models;
            self.catalog_scope = scope_for(&config.base_url, config.kind).ok();
            self.catalog_endpoint.clone_from(&self.catalog_scope);
            // A list restored from the provider's own disk cache has no known age: show it, and
            // revalidate it once when the picker next opens.
            self.catalog_at = None;
        }
    }

    /// How many models this endpoint listed when it last answered, for the form that tests it.
    /// `None` until the address in the form has answered.
    pub(super) fn listed_models(&self, config: &Config) -> Option<usize> {
        let scope = scope_for(&config.base_url, config.kind).ok()?;
        (self.catalog_at.is_some() && self.catalog_scope.as_ref() == Some(&scope)).then_some(self.catalog.len())
    }

    pub fn invalidate(&mut self) {
        if self.usage_loading && self.usage_apply.is_none() {
            self.usage_request = None;
            self.usage_loading = false;
        }
        self.generation = self.generation.wrapping_add(1);
        self.loading = false;
        self.catalog.clear();
        self.catalog_scope = None;
        self.catalog_endpoint = None;
        self.catalog_at = None;
        self.catalog_retry_at = None;
        self.catalog_pending = false;
        self.catalog_apply_route = None;
        self.catalog_draft = false;
        self.error = None;
    }
    pub fn load_options(&mut self, config: &Config) {
        let endpoint = self.option_endpoint(config);
        self.options = scope_for(&config.base_url, config.kind)
            .ok()
            .and_then(|wanted| {
                self.saved
                    .entries
                    .iter()
                    .find(|entry| entry.scope == wanted && entry.model == config.model && entry.kind == config.kind && entry.endpoint == endpoint)
                    .map(|entry| entry.options.clone())
            })
            .unwrap_or_else(|| {
                let provider_group = config.cliproxyapi.as_deref()
                    .and_then(|settings| settings.imported.as_ref())
                    .and_then(|profile| profile.selected.as_ref())
                    .filter(|selected| selected.model.as_deref().is_none_or(|id| id == config.model))
                    .and_then(|selected| selected.group.clone());
                GenerationOptions { provider_group, ..Default::default() }
            });
        // The catalog is authoritative for a catalog-routed model's native protocol. Keep a
        // saved protocol when no catalog is loaded yet; clear a stale one once the list is known.
        if config.kind.uses_catalog_route() && !self.catalog.is_empty() {
            let route = self.catalog.iter().find(|model| model.id == config.model).and_then(|model| {
                let protocol = model.recommended_api.clone();
                protocol.map(|protocol| {
                    let base_url = model.api.get(&protocol).and_then(|api| api.base_url.clone());
                    let reasoning_field = model.reasoning_field(&protocol).map(str::to_owned);
                    (protocol, base_url, reasoning_field, model.reasoning_efforts.clone())
                })
            });
            match route {
                Some((protocol, base_url, reasoning_field, reasoning_efforts)) => {
                    self.options.api_protocol = Some(protocol);
                    self.options.api_base_url = base_url;
                    self.options.reasoning_field = reasoning_field;
                    self.options.reasoning_efforts = reasoning_efforts;
                }
                None => {
                    self.options.api_protocol = None;
                    self.options.api_base_url = None;
                    self.options.reasoning_field = None;
                    self.options.reasoning_efforts.clear();
                }
            }
        }
        self.drop_ineligible_persistent_effort(config);
        self.show_options();
    }
    /// A saved `persistent` effort only survives on a direct Codex Astra route;
    /// any other model, provider kind, or endpoint resets it to the default.
    fn drop_ineligible_persistent_effort(&mut self, config: &Config) -> bool {
        if self.options.reasoning_effort.as_deref() != Some("persistent") {
            return false;
        }
        let model = self
            .catalog
            .iter()
            .find(|model| model.id == config.model)
            .cloned()
            .unwrap_or_else(|| Model { id: config.model.clone(), ..Default::default() });
        if mercury_engine::models::supports_persistent_reasoning(config, &model) {
            return false;
        }
        self.options.reasoning_effort = None;
        if self.reasoning == "persistent" {
            self.reasoning.clear();
        }
        true
    }
    /// Fills the option fields from the options in use.
    fn show_options(&mut self) {
        self.temperature = self
            .options
            .temperature
            .map(|value| value.to_string())
            .unwrap_or_default();
        self.max_output = self
            .options
            .max_output_tokens
            .map(|value| value.to_string())
            .unwrap_or_default();
        self.reasoning = self.options.reasoning_effort.clone().unwrap_or_default();
    }
    fn option_endpoint(&self, config: &Config) -> Option<String> {
        (config.kind == ProviderKind::CliProxyApi).then(|| self.selected_endpoint.clone()).flatten()
    }

    pub(super) fn save_options(&mut self, config: &Config) -> Result<(), String> {
        if !self.options_readable {
            return Err(
                tr("Saved model options could not be read; existing values were left unchanged.")
                    .into(),
            );
        }
        let wanted = scope_for(&config.base_url, config.kind).map_err(|e| e.to_string())?;
        self.options.validate().map_err(|e| e.to_string())?;
        let endpoint = self.option_endpoint(config);
        if let Some(entry) = self
            .saved
            .entries
            .iter_mut()
            .find(|entry| entry.scope == wanted && entry.model == config.model && entry.kind == config.kind && entry.endpoint == endpoint)
        {
            entry.options = self.options.clone();
        } else {
            if self.saved.entries.len() >= 512 {
                return Err(tr("Model settings storage limit reached").into());
            }
            self.saved.entries.push(OptionEntry {
                scope: wanted,
                model: config.model.clone(),
                kind: config.kind,
                options: self.options.clone(),
                endpoint,
            });
        }
        let dir = self
            .dir
            .as_ref()
            .ok_or(tr("Private provider storage is unavailable"))?;
        let path = dir.join("model-options.json");
        if std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return Err(tr("Model settings file must not be a link").into());
        }
        let mut file = tempfile::NamedTempFile::new_in(dir).map_err(|e| e.to_string())?;
        serde_json::to_writer_pretty(&mut file, &self.saved).map_err(|e| e.to_string())?;
        file.flush().map_err(|e| e.to_string())?;
        file.as_file().sync_all().map_err(|e| e.to_string())?;
        file.persist(path).map_err(|e| e.error.to_string())?;
        Ok(())
    }
    fn reload_endpoints(&mut self) {
        if let Some(vault) = &self.vault {
            match vault.list() {
                Ok(endpoints) => self.endpoints = endpoints,
                Err(error) => self.error = Some(error.to_string()),
            }
        }
    }
}

/// The provider the chats use: what a message is sent with.
pub(super) struct ActiveProvider {
    config: Config,
    selected_endpoint: Option<String>,
    endpoint_name: String,
    options: GenerationOptions,
}

impl ActiveProvider {
    /// The saved endpoint was removed. A provider that used it keeps its address and model and
    /// loses the key and the selection, so it cannot bring the removed credential back.
    fn forget_endpoint(&mut self, id: &str) {
        if self.selected_endpoint.as_deref() == Some(id) {
            self.config.api_key.clear();
            self.config.cliproxyapi = None;
            self.selected_endpoint = None;
        }
    }
}

/// What one message means for the endpoint form, noted before the message is applied.
pub(super) struct EndpointDraft {
    /// The provider in use, when the form was not open yet.
    active: Option<ActiveProvider>,
    /// The message chooses a saved endpoint to use, which is not a draft.
    uses_saved: bool,
}

pub(super) fn image_endpoint(config: &Config) -> Option<String> {
    let scope = scope_for(&config.base_url, config.kind).ok()?;
    if portal::is_portal(&scope) && config.api_key.is_empty() {
        if !config.kind.is_auto() {
            return None;
        }
        let endpoint = portal::current_inference_endpoint()?;
        let endpoint = scope_for(&endpoint, config.kind).ok()?;
        // The welcome host chooses its own model instead of the desktop's selection.
        return (endpoint != portal::WELCOME).then_some(endpoint);
    }
    Some(scope)
}

impl Mercury {
    pub(super) fn discover_models(&mut self) -> Task<Message> {
        self.load_model_catalog(true)
    }

    /// Lists the models of an endpoint the user just saved or chose to use, and applies the route
    /// its catalog recommends. Any other request made from the endpoint form is only a test.
    fn discover_saved_models(&mut self) -> Task<Message> {
        let listing = self.discover_models();
        self.models.catalog_draft = false;
        listing
    }

    /// The Custom Endpoints form is open. What is typed, tested or picked there is a draft: the
    /// vault, the model in use and a remote gateway change when the user saves, and not before.
    pub(super) fn drafting_endpoint(&self) -> bool {
        self.screen == Screen::Provider && self.settings_view == settings::View::CustomEndpoints
    }

    fn active_provider(&self) -> ActiveProvider {
        ActiveProvider {
            config: self.config.clone(),
            selected_endpoint: self.models.selected_endpoint.clone(),
            endpoint_name: self.models.endpoint_name.clone(),
            options: self.models.options.clone(),
        }
    }

    pub(super) fn endpoint_draft(&self, message: &Message) -> EndpointDraft {
        EndpointDraft {
            active: (!self.drafting_endpoint()).then(|| self.active_provider()),
            uses_saved: matches!(message, Message::Models(Action::UseEndpoint(_))),
        }
    }

    /// Keeps the endpoint form a draft across one message. Opening the form holds the provider
    /// that was in use, and leaving it puts that provider back, so a message sent afterwards
    /// never goes to an address that was only typed or tested. Saving, or choosing a saved
    /// endpoint to use, replaces what is held. Returns whether the message only moved the draft,
    /// so the chat's settings are not applied again for it.
    pub(super) fn settle_endpoint_draft(&mut self, draft: EndpointDraft) -> bool {
        let drafting = self.drafting_endpoint();
        let mut restored = false;
        match (draft.active, drafting) {
            (Some(active), true) => self.models.held = Some(active),
            (None, false) => {
                if let Some(active) = self.models.held.take() {
                    restored = true;
                    self.config = active.config;
                    self.models.selected_endpoint = active.selected_endpoint;
                    self.models.endpoint_name = active.endpoint_name;
                    self.models.cliproxyapi_group = Default::default();
                    self.models.invalidate();
                    self.models.restore_catalog(&self.config);
                    self.models.options = active.options;
                    self.models.show_options();
                }
            }
            _ => {}
        }
        restored || (drafting && !draft.uses_saved)
    }

    /// The form's provider was saved or chosen for use: it is what leaving the form keeps.
    fn commit_endpoint_draft(&mut self) {
        if self.models.held.is_some() {
            self.models.held = Some(self.active_provider());
        }
    }

    /// Stops using a removed endpoint, in the provider in use and in the one held for leaving
    /// the form, so neither can send with its key again.
    fn forget_endpoint(&mut self, id: &str) {
        if self.models.selected_endpoint.as_deref() == Some(id) {
            self.config.api_key.clear();
            self.config.cliproxyapi = None;
            self.models.cliproxyapi_group = Default::default();
            self.models.selected_endpoint = None;
            self.models.invalidate();
        }
        if let Some(held) = &mut self.models.held {
            held.forget_endpoint(id);
        }
    }

    /// Takes the picked model. From the endpoint form it only fills the form in, like typing the
    /// model ID. Anywhere else it becomes the model in use, here and on a remote gateway.
    fn select_model(&mut self, id: String, group: Option<String>) -> Task<Message> {
        let listed = self.models.catalog.iter().any(|model| model.id == id
            && group.as_ref().map_or(!model.group_only, |group| model.provider_groups.contains(group)));
        if !listed && !(self.is_portal() && id == portal::AUTO_MODEL && group.is_none()) {
            return Task::none();
        }
        // Enter on the row that is already chosen keeps the options the catalog gives
        // it and changes nothing this picker has to persist or push.
        let unchanged = id == self.config.model
            && group.as_deref() == self.models.options.provider_group.as_deref();
        self.config.model = id;
        self.models.load_options(&self.config);
        self.models.options.provider_group = group;
        let restore = self.close_model_picker();
        if unchanged || self.drafting_endpoint() {
            return restore;
        }
        let result = self.persist_provider(false).and_then(|()| {
            if matches!(self.config.kind, ProviderKind::CliProxyApi) || self.config.kind.uses_catalog_route() {
                self.models.save_options(&self.config)?;
            }
            Ok(())
        });
        let push = if let Err(error) = result {
            self.models.error = Some(error);
            Task::none()
        } else if self.running {
            self.hold_provider_push();
            Task::none()
        } else {
            self.note(tr("Model selected"));
            self.apply_with_usage(false)
        };
        Task::batch([restore, push])
    }

    fn load_model_catalog(&mut self, refresh: bool) -> Task<Message> {
        let key = match scope_for(&self.config.base_url, self.config.kind) {
            Ok(value) => value,
            Err(error) => {
                self.models.error = Some(error.to_string());
                return Task::none();
            }
        };
        self.models.generation = self.models.generation.wrapping_add(1);
        self.models.loading = true;
        self.models.catalog_apply_route = if refresh { self.catalog_gateway() } else { None };
        self.models.catalog_draft = self.drafting_endpoint();
        self.models.error = None;
        let request = CatalogRequest {
            generation: self.models.generation,
            scope: key,
            owner: self.catalog_owner(),
        };
        let config = self.config.clone();
        Task::perform(
            async move {
                mercury_engine::models::list_catalog_with_endpoint(config, refresh)
                    .await
                    .map_err(|e| format!("{e:#}"))
            },
            move |result| Message::Models(Action::Loaded(request.clone(), result)),
        )
    }
    fn catalog_gateway(&self) -> Option<remote::Route> {
        let root = self.library.as_ref()?.root();
        remote::Route::selected(root, &self.connections).ok()
    }
    /// The profile, provider, endpoint and credential a catalog is listed for. A reply to another
    /// owner's request must not replace this picker's list.
    pub(super) fn catalog_owner(&self) -> u64 {
        catalog_key(
            self.library.as_ref().map(|library| library.root()),
            self.models.selected_endpoint.as_deref(),
            &self.config,
        )
    }
    /// What this picker's in-flight catalog request would be now, so a reply can be matched to it.
    pub(super) fn catalog_request(&self) -> CatalogRequest {
        CatalogRequest {
            generation: self.models.generation,
            scope: scope_for(&self.config.base_url, self.config.kind).unwrap_or_default(),
            owner: self.catalog_owner(),
        }
    }
    /// A cached list is shown at once; a missing or stale one asks the owner, once, unless the
    /// last attempt failed recently. Opening the picker never dials a gateway or another machine.
    fn revalidate_catalog_if_due(&mut self, now: Instant) -> Task<Message> {
        if self.models.loading {
            return Task::none();
        }
        let stale = self.models.catalog.is_empty()
            || catalog_is_stale(self.models.catalog_at, now);
        if !stale || catalog_backoff_active(self.models.catalog_retry_at, now) {
            return Task::none();
        }
        self.load_model_catalog(false)
    }
    /// Saving or selecting a provider while connected remotely also applies it
    /// to the gateway that is actually running the chats.
    pub(super) fn push_provider_to_remote(&mut self) -> Task<Message> {
        match self.connections.config.mode {
            connections::Mode::Local | connections::Mode::Cloud => return Task::none(),
            connections::Mode::Remote | connections::Mode::Ssh => {}
        }
        if self.is_portal() {
            self.models.error = Some(tr("Nous Portal sign-in stays local; save the remote gateway's own endpoint and key instead.").into());
            return Task::none();
        }
        let conn = match self.chat_connection() {
            Ok(conn) => conn,
            Err(error) => {
                self.models.error = Some(error);
                return Task::none();
            }
        };
        let body = remote_provider_payload(&self.config, &self.models.options);
        Task::perform(
            async move { conn.request("provider.set", body).await },
            |result| Message::Models(Action::ProviderPushed(result)),
        )
    }
    fn begin_usage(&mut self) -> UsageRequest {
        let request = UsageRequest {
            id: uuid::Uuid::new_v4(),
            owner: self.catalog_owner(),
            mode: self.connections.config.mode,
            gateway: self.chat.route_key(),
        };
        self.models.usage_request = Some(request.clone());
        self.models.usage_loading = true;
        self.models.usage_error = None;
        self.models.usage = None;
        request
    }

    #[cfg(test)]
    fn current_usage(&self, request: &UsageRequest) -> bool {
        self.models.usage_request.as_ref() == Some(request) && request.matches(self)
    }

    fn usage_blocked(&self) -> bool {
        self.models.usage_apply.as_ref().is_some_and(|r| r.matches(self))
    }

    fn usage_display(&self) -> (bool, bool, bool) {
        let current = self.models.usage_request.as_ref().is_some_and(|r| r.matches(self));
        let loading = current && self.models.usage_loading;
        (current, loading, !self.running && !loading && !self.usage_blocked())
    }

    fn usage_error(&self, current: bool) -> Option<&str> {
        if current {
            self.models.usage_error.as_deref()
        } else {
            self.usage_blocked().then(|| tr("Apply provider settings on the gateway to refresh usage."))
        }
    }

    fn apply_with_usage(&mut self, refresh: bool) -> Task<Message> {
        let push = self.push_provider_to_remote();
        if !matches!(self.connections.config.mode, connections::Mode::Remote | connections::Mode::Ssh) {
            return if refresh { self.refresh_opencode_usage() } else { push };
        }
        if self.config.kind != ProviderKind::OpenCodeGo {
            return push;
        }
        // Even a cold catalog can finish before provider.set. Keep reads blocked until it succeeds.
        let request = self.begin_usage();
        self.models.usage_apply = Some(request.clone());
        if push.units() == 0 {
            self.models.usage_loading = false;
            self.models.usage_error = self.models.error.clone();
            return push;
        }
        push.map(move |message| match message {
            Message::Models(Action::ProviderPushed(result)) =>
                Message::Models(Action::UsageApplied(request.clone(), result)),
            other => other,
        })
    }

    fn usage_applied(&mut self, request: UsageRequest, result: Result<serde_json::Value, String>) -> Task<Message> {
        if self.models.usage_apply.as_ref() != Some(&request) {
            return Task::none();
        }
        let refresh = result.is_ok();
        if self.models.usage_request.as_ref() == Some(&request) {
            self.models.usage_loading = false;
            self.models.usage_error = result.as_ref().err().cloned();
        }
        if refresh {
            self.models.usage_apply = None;
        }
        if !request.matches(self) { return Task::none(); }
        let push = self.models_update(Action::ProviderPushed(result));
        if refresh { Task::batch([push, self.refresh_opencode_usage()]) } else { push }
    }

    fn usage_loaded(&mut self, request: UsageRequest, result: Result<mercury_engine::models::GoUsage, String>) {
        if !self.models.usage_loading || self.models.usage_request.as_ref() != Some(&request) { return; }
        self.models.usage_loading = false;
        if !request.matches(self) { return; }
        match result {
            Ok(usage) => {
                self.models.usage = Some(usage);
                self.models.usage_error = None;
            }
            Err(error) => {
                self.models.usage = None;
                self.models.usage_error = Some(error);
            }
        }
    }

    fn refresh_opencode_usage(&mut self) -> Task<Message> {
        if self.usage_blocked() {
            return Task::none();
        }
        self.models.usage_error = None;
        if self.config.kind != ProviderKind::OpenCodeGo {
            self.models.usage = None;
            self.models.usage_request = None;
            self.models.usage_loading = false;
            return Task::none();
        }
        match self.connections.config.mode {
            connections::Mode::Remote | connections::Mode::Ssh => {
                let conn = match self.chat_connection() {
                    Ok(conn) => conn,
                    Err(error) => {
                        let request = self.begin_usage();
                        self.usage_loaded(request, Err(error));
                        return Task::none();
                    }
                };
                let request = self.begin_usage();
                Task::perform(
                    async move {
                        conn.request("provider.usage", serde_json::json!({})).await
                            .and_then(|value| serde_json::from_value(value)
                                .map_err(|error| crate::tr_format!("Invalid OpenCode Go usage: {error}", "OpenCode Go 用量无效：{error}", "OpenCode Go 用量無效：{error}")))
                    },
                    move |result| Message::Models(Action::UsageLoaded(request.clone(), result)),
                )
            }
            connections::Mode::Local | connections::Mode::Cloud => {
                let config = self.config.clone();
                let request = self.begin_usage();
                Task::perform(
                    async move {
                        mercury_engine::models::opencode_go_usage(config).await
                            .map_err(|error| format!("{error:#}"))
                    },
                    move |result| Message::Models(Action::UsageLoaded(request.clone(), result)),
                )
            }
        }
    }

    fn refresh_perception_runtime(&self) -> Task<Message> {
        #[cfg(feature = "reliquary")]
        if let Some(library) = self.library.as_ref()
            && mercury_reliquary_plugin::switchboard_config(library.root()).is_ok_and(|config| {
                config.model(mercury_reliquary_plugin::ModelSlot::GeneralDecision).is_some()
            })
        {
            return self.sync_workspace_memory(library.root().to_owned());
        }
        Task::none()
    }

    pub(super) fn close_model_picker(&mut self) -> Task<Message> {
        self.models.picker = false;
        match self.models.return_focus.take() {
            Some(id) => iced::widget::operation::focus(id),
            None => Task::none(),
        }
    }

    fn take_catalog_route(&mut self, coalesced: bool) -> bool {
        let gateway = self.models.catalog_apply_route.take();
        let remote = matches!(self.connections.config.mode, connections::Mode::Remote | connections::Mode::Ssh);
        // A passive refresh cannot establish ownership of a remote route, and testing a
        // draft must leave the saved selection alone.
        let draft = std::mem::take(&mut self.models.catalog_draft);
        !draft && (!remote || (!coalesced && gateway.is_some() && gateway == self.catalog_gateway()))
    }

    fn recheck_catalog_effort(&mut self, owner: u64) {
        // Direct Codex has no cached catalog to reapply this withdrawal on restart.
        if self.models.drop_ineligible_persistent_effort(&self.config)
            && let Err(error) = self.models.save_options(&self.config)
        {
            self.models.error = Some(error);
        }
        // A refresh can finish while the endpoint form holds the provider to restore on cancel.
        // Retire its unsupported effort too, without adopting any of the draft's fields.
        if let Some(active) = &mut self.models.held
            && active.options.reasoning_effort.as_deref() == Some("persistent")
            && catalog_key(self.library.as_ref().map(|library| library.root()),
                active.selected_endpoint.as_deref(), &active.config) == owner
            && let Some(model) = self.models.catalog.iter().find(|model| model.id == active.config.model)
            && !mercury_engine::models::supports_persistent_reasoning(&active.config, model)
        {
            active.options.reasoning_effort = None;
        }
    }

    pub(super) fn models_update(&mut self, action: Action) -> Task<Message> {
        match action {
            Action::Open => {
                if self.models.picker {
                    return iced::widget::operation::focus(SEARCH_INPUT);
                }
                self.models.picker = true;
                self.models.query.clear();
                // Fallback target when a button click already cleared input focus; a live
                // `is_focused` match from `FOCUS_TARGETS` overrides this before dismissal.
                self.models.return_focus = if self.screen == Screen::Chat || self.hud.on {
                    Some(super::COMPOSER_ID)
                } else if self.screen == Screen::Provider
                    && self.settings_view == settings::View::Models
                {
                    Some(MODEL_ID_INPUT)
                } else if self.screen == Screen::Provider
                    && matches!(
                        self.settings_view,
                        settings::View::ApiKeys | settings::View::CustomEndpoints
                    )
                {
                    Some(settings::PROVIDER_MODEL_INPUT)
                } else {
                    None
                };
                let probe = Task::batch(FOCUS_TARGETS.into_iter().map(|id| {
                    iced::widget::operation::is_focused(id)
                        .map(move |focused| Message::Models(Action::CapturedFocus(id, focused)))
                }));
                let capture_then_focus = probe.chain(iced::widget::operation::focus(SEARCH_INPUT));
                // The cached list is drawn immediately; a cold or stale one revalidates once
                // without touching the current model, the search or the focus.
                let revalidate = self.revalidate_catalog_if_due(Instant::now());
                return Task::batch([revalidate, capture_then_focus]);
            }
            Action::CapturedFocus(id, true) if self.models.picker => {
                self.models.return_focus = Some(id);
            }
            Action::CapturedFocus(_, _) => {}
            Action::Close => return self.close_model_picker(),
            Action::Query(value) => self.models.query = value,
            Action::Refresh => {
                // The explicit control asks again now, even after a failed refresh.
                self.models.catalog_retry_at = None;
                return self.discover_models();
            }
            Action::CatalogChanged(route) => {
                // A notification for another machine, endpoint or profile owns another list.
                if route != self.chat.route_event_key() {
                    return Task::none();
                }
                // The list this picker holds is stale now. An open picker revalidates it in
                // place; a closed one does so on its next open, so a notification never wakes
                // anything or spends a request on a picker nobody is looking at.
                self.models.catalog_at = None;
                if !self.models.picker {
                    return Task::none();
                }
                if self.models.loading {
                    // One trailing revalidation covers every notification that landed mid-flight.
                    self.models.catalog_pending = true;
                    return Task::none();
                }
                let now = Instant::now();
                if catalog_backoff_active(self.models.catalog_retry_at, now) {
                    return Task::none();
                }
                self.models.catalog_retry_at = None;
                return self.load_model_catalog(false);
            }
            Action::Loaded(request, result) => {
                // A late answer for another profile, endpoint or account, or for a request this
                // picker already superseded, must not replace the newer list or its loading state.
                if request != self.catalog_request() {
                    return Task::none();
                }
                self.models.loading = false;
                let coalesced = std::mem::take(&mut self.models.catalog_pending);
                let apply_route = self.take_catalog_route(coalesced);
                let mut next = Task::none();
                match result {
                    Ok((endpoint, catalog)) => {
                        self.models.catalog = catalog;
                        self.models.catalog_scope = Some(request.scope.clone());
                        self.models.catalog_endpoint = scope_for(&endpoint, self.config.kind).ok();
                        self.models.catalog_at = Some(Instant::now());
                        self.models.catalog_retry_at = None;
                        self.models.error = None;
                        self.portal_connected = portal::is_available();
                        if apply_route {
                            self.recheck_catalog_effort(request.owner);
                        }
                        if apply_route && self.config.kind.uses_catalog_route() {
                            let mut route_changed = false;
                            if let Some(model) = self.models.catalog.iter().find(|model| model.id == self.config.model) {
                                let before = self.models.options.native_route();
                                let protocol = model.recommended_api.clone();
                                self.models.options.api_protocol.clone_from(&protocol);
                                self.models.options.api_base_url = protocol.as_deref()
                                    .and_then(|protocol| model.api.get(protocol))
                                    .and_then(|api| api.base_url.clone());
                                self.models.options.reasoning_field = protocol.as_deref()
                                    .and_then(|protocol| model.reasoning_field(protocol))
                                    .map(str::to_owned);
                                self.models.options.reasoning_efforts = model.reasoning_efforts.clone();
                                if let Err(error) = self.models.save_options(&self.config) {
                                    self.models.error = Some(error);
                                }
                                if let Some(id) = self.models.selected_endpoint.clone() {
                                    let route = self.models.options.native_route();
                                    let vault = self.models.vault.clone();
                                    if let Some(vault) = vault
                                        && let Err(error) = vault.set_route(&id, (!route.is_empty()).then_some(&route))
                                    {
                                        self.models.error = Some(error.to_string());
                                    }
                                }
                                // Only a route the gateway does not already hold is worth pushing:
                                // an unchanged recommendation leaves the gateway record alone.
                                route_changed = self.models.options.native_route() != before;
                            }
                            // A refreshed catalog can change `recommended_api`; push the new
                            // route so the gateway's endpoint record is not left stale.
                            next = if should_push_provider_route(route_changed, self.models.selected_endpoint.is_some()) {
                                self.apply_with_usage(self.config.kind == ProviderKind::OpenCodeGo)
                            } else {
                                self.refresh_opencode_usage()
                            };
                        }
                    }
                    Err(error) => {
                        if self.is_portal()
                            && (error.contains("HTTP 401") || error.contains("HTTP 403"))
                        {
                            self.portal_connected = false;
                        }
                        // The cached list stays on screen; the next open waits out the backoff
                        // instead of dialling an offline provider again.
                        self.models.catalog_retry_at = Some(Instant::now() + CATALOG_RETRY_AFTER);
                        self.models.error = Some(error);
                    }
                }
                if coalesced && self.models.error.is_none() {
                    next = Task::batch([next, self.load_model_catalog(false)]);
                }
                return next;
            }
            Action::Select(id, group) => return self.select_model(id, group),
            Action::CliproxyApi(action) if !self.running && self.config.kind == ProviderKind::CliProxyApi => {
                cliproxyapi::update(self, action);
            }
            Action::Fallback(action) if !self.running => fallbacks::update(self, action),
            Action::Preset(preset) if !self.running => {
                self.settings_view = preset.page();
                self.screen = Screen::Provider;
                self.config = Config {
                    kind: preset.kind(),
                    commandcode_env_zdr: None,
                    cliproxyapi: None,
                    base_url: preset.base().into(),
                    model: if preset == Preset::Nous {
                        portal::AUTO_MODEL.into()
                    } else if preset == Preset::OpenRouter {
                        mercury_engine::DEFAULT_MODEL.into()
                    } else {
                        String::new()
                    },
                    api_key: String::new(),
                };
                self.models.selected_endpoint = None;
                self.models.cliproxyapi_group = Default::default();
                self.models.endpoint_name = preset.name().into();
                if let Some(profile) = self
                    .models
                    .endpoints
                    .iter()
                    .find(|profile| {
                        preset != Preset::CliProxyApi
                            && profile.kind == self.config.kind
                            && scope_for(&profile.base_url, profile.kind).ok() == scope_for(&self.config.base_url, self.config.kind).ok()
                    })
                    .cloned()
                {
                    return self.models_update(Action::UseEndpoint(profile.id));
                }
                self.models.invalidate();
                self.models.load_options(&self.config);
                if preset == Preset::Nous && self.portal_connected {
                    return self.discover_models();
                }
            }
            Action::Name(value) => self.models.endpoint_name = value,
            Action::UseEndpoint(id) if !self.running => {
                match self
                    .models
                    .vault
                    .as_ref()
                    .ok_or_else(|| tr("Private provider storage is unavailable").to_owned())
                    .and_then(|vault| vault.config(&id).map_err(|e| e.to_string()))
                {
                    Ok(config) => {
                        self.config = config;
                        self.models.cliproxyapi_group = Default::default();
                        self.models.selected_endpoint = Some(id.clone());
                        self.models.endpoint_name = self
                            .models
                            .endpoints
                            .iter()
                            .find(|entry| entry.id == id)
                            .map(|entry| endpoint_display_name(entry).to_owned())
                            .unwrap_or_default();
                        self.models.invalidate();
                        self.models.restore_catalog(&self.config);
                        self.models.load_options(&self.config);
                        if self.config.kind.uses_catalog_route()
                            && let Some(profile) = self.models.endpoints.iter().find(|profile| profile.id == id)
                        {
                            self.models.options.fill_native_route(&saved_native_route(profile));
                        }
                        if let Err(error) = Preferences::save(&self.config, Some(&id)) {
                            self.models.error = Some(error);
                        }
                        self.commit_endpoint_draft();
                        let discover = if self.models.catalog_scope.is_none() {
                            self.discover_saved_models()
                        } else {
                            Task::none()
                        };
                        let usage = should_refresh_go_usage(self.config.kind, self.models.catalog_scope.is_some());
                        return Task::batch([discover, self.apply_with_usage(usage)]);
                    }
                    Err(error) => self.models.error = Some(error),
                }
            }
            Action::RemoveEndpoint(id) if !self.running => {
                let result = self
                    .models
                    .vault
                    .as_ref()
                    .ok_or_else(|| tr("Private provider storage is unavailable").to_owned())
                    .and_then(|vault| vault.remove(&id).map_err(|e| e.to_string()));
                match result {
                    Ok(()) => {
                        self.forget_endpoint(&id);
                        self.models.reload_endpoints();
                        self.note(tr("Endpoint disconnected"));
                        return self.refresh_perception_runtime();
                    }
                    Err(error) => self.models.error = Some(error),
                }
            }
            Action::SaveEndpoint | Action::ApplyProvider(_) if !self.running => {
                let close = matches!(action, Action::ApplyProvider(true));
                match self.persist_provider(close) {
                    Ok(()) => {
                        self.note(tr("Provider settings saved"));
                        let refresh = self.refresh_perception_runtime();
                        let push = self.apply_with_usage(false);
                        if !close {
                            return Task::batch([self.discover_saved_models(), refresh, push]);
                        }
                        return Task::batch([refresh, push]);
                    }
                    Err(error) => self.models.error = Some(error),
                }
            }
            Action::Disconnect if !self.running && !self.models.disconnecting => {
                if let Some(cancel) = self.portal_cancel.take() {
                    cancel.cancel();
                }
                self.portal_id = self.portal_id.wrapping_add(1);
                self.portal_login = None;
                self.portal_starting = false;
                self.models.disconnecting = true;
                return Task::perform(
                    async { portal::disconnect().await.map_err(|e| e.to_string()) },
                    |result| Message::Models(Action::Disconnected(result)),
                );
            }
            Action::Disconnected(result) => {
                self.models.disconnecting = false;
                match result {
                    Ok(()) => {
                        self.portal_connected = false;
                        if self.is_portal() {
                            self.config.api_key.clear();
                            self.models.invalidate();
                        }
                        self.note(tr("Nous Portal disconnected"));
                    }
                    Err(error) => self.models.error = Some(error),
                }
            }
            Action::Temperature(value) => self.models.temperature = value,
            Action::MaxOutput(value) => self.models.max_output = value,
            Action::Reasoning(value) => self.models.reasoning = value,
            Action::ResetOptions if !self.running => {
                self.models.error = None;
                self.models.options = GenerationOptions {
                    provider_group: self.models.options.provider_group.take(),
                    api_protocol: self.models.options.api_protocol.take(),
                    api_base_url: self.models.options.api_base_url.take(),
                    reasoning_field: self.models.options.reasoning_field.take(),
                    reasoning_efforts: std::mem::take(&mut self.models.options.reasoning_efforts),
                    zdr: self.models.options.zdr,
                    ..Default::default()
                };
                self.models.temperature.clear();
                self.models.max_output.clear();
                self.models.reasoning.clear();
                if let Err(error) = self.models.save_options(&self.config) {
                    self.models.error = Some(error);
                } else {
                    self.note(tr("Model defaults restored"));
                }
            }
            Action::ToggleZdr if !self.running && self.config.kind.is_commandcode() => {
                self.models.error = None;
                self.models.options.zdr = !self.models.options.zdr;
                if let Err(error) = self.models.save_options(&self.config) {
                    self.models.error = Some(error);
                } else if let (Some(vault), Some(id)) =
                    (self.models.vault.clone(), self.models.selected_endpoint.clone())
                {
                    let route = self.models.options.native_route();
                    if let Err(error) = vault.set_route(&id, Some(&route)) {
                        self.models.error = Some(error.to_string());
                    }
                }
                let push = self.push_provider_to_remote();
                return push;
            }
            Action::SaveOptions if !self.running => {
                self.models.error = None;
                let result = (|| -> Result<(), String> {
                    let model = self
                        .models
                        .current_model(&self.config)
                        .ok_or(tr("Refresh the model catalog before changing model options"))?;
                    let parse = |text: &str| -> Result<Option<f64>, String> {
                        if text.trim().is_empty() {
                            Ok(None)
                        } else {
                            text.trim()
                                .parse()
                                .map(Some)
                                .map_err(|_| tr("Enter a valid temperature").into())
                        }
                    };
                    let max = if self.models.max_output.trim().is_empty() {
                        None
                    } else {
                        Some(
                            self.models
                                .max_output
                                .trim()
                                .parse::<u32>()
                                .map_err(|_| tr("Enter a whole number of output tokens"))?,
                        )
                    };
                    if let (Some(max), Some(limit)) = (max, model.max_output_tokens) {
                        if u64::from(max) > limit {
                            return Err(crate::tr_format!(
                                "This model supports at most {limit} output tokens", "此模型最多支持输出 {limit} 个词元", "此模型最多支援輸出 {limit} 個Token"
                            ));
                        }
                    }
                    let supported_max =
                        model.supports("max_tokens") || model.supports("max_completion_tokens");
                    self.models.options = GenerationOptions {
                        temperature: if model.supports("temperature") {
                            parse(&self.models.temperature)?
                        } else {
                            None
                        },
                        max_output_tokens: if supported_max { max } else { None },
                        fast: model.supports("service_tier") && self.models.options.fast,
                        reasoning_effort: if (model.supports("reasoning")
                            || model.supports("reasoning_effort"))
                            && !self.models.reasoning.is_empty()
                            && (self.models.reasoning != "persistent"
                                || mercury_engine::models::supports_persistent_reasoning(
                                    &self.config,
                                    &model,
                                ))
                        {
                            Some(self.models.reasoning.clone())
                        } else {
                            None
                        },
                        provider_group: self.models.options.provider_group.clone(),
                        reasoning_object: model.supports("reasoning"),
                        max_completion_tokens: model.supports("max_completion_tokens")
                            && !model.supports("max_tokens"),
                        api_protocol: self.models.options.api_protocol.clone(),
                        api_base_url: self.models.options.api_base_url.clone(),
                        reasoning_field: self.models.options.reasoning_field.clone(),
                        reasoning_efforts: self.models.options.reasoning_efforts.clone(),
                        zdr: self.models.options.zdr,
                        ..Default::default()
                    };
                    self.models.save_options(&self.config)
                })();
                match result {
                    Ok(()) => self.note(tr("Model settings saved")),
                    Err(error) => self.models.error = Some(error),
                }
            }
            Action::RefreshUsage if !self.running => return self.refresh_opencode_usage(),
            Action::UsageApplied(request, result) => return self.usage_applied(request, result),
            Action::UsageLoaded(request, result) => self.usage_loaded(request, result),
            Action::ProviderPushed(result) => match result {
                Ok(_) => {
                    self.note(tr("Provider applied to the remote gateway"));
                    return self.refresh_gateway_chat();
                }
                Err(error) => self.models.error = Some(error),
            },
            _ => {}
        }
        Task::none()
    }
    fn persist_provider(&mut self, close: bool) -> Result<(), String> {
        self.config.validate().map_err(|e| e.to_string())?;
        if !self.is_portal() {
            let name = if self.models.endpoint_name.trim().is_empty() {
                builtin_api_key_provider(self.config.kind, &self.config.base_url)
                    .unwrap_or_else(|| tr("Custom endpoint"))
            } else {
                &self.models.endpoint_name
            };
            let vault = self
                .models
                .vault
                .as_ref()
                .ok_or(tr("Private provider storage is unavailable"))?;
            let saved = vault
                .save(self.models.selected_endpoint.as_deref(), name, &self.config)
                .map_err(|e| e.to_string())?;
            let route = self.config.kind.uses_catalog_route()
                .then(|| self.models.options.native_route())
                .unwrap_or_default();
            vault.set_route(&saved.id, (!route.is_empty()).then_some(&route)).map_err(|e| e.to_string())?;
            self.models.selected_endpoint = Some(saved.id);
            self.models.reload_endpoints();
        }
        Preferences::save(&self.config, self.models.selected_endpoint.as_deref())?;
        self.models.drop_ineligible_persistent_effort(&self.config);
        self.commit_endpoint_draft();
        if close {
            self.screen = Screen::Chat;
            self.models.picker = false;
        }
        Ok(())
    }
}

fn picker_title() -> iced::widget::Text<'static> {
    text(tr("Select a model")).size(16).font(ui::medium())
}

pub(super) fn picker(app: &Mercury) -> Element<'_, Message> {
    let p = ui::palette(app.dark);
    let head = row![
        picker_title(),
        Space::new().width(Fill),
        button(text("×").size(20))
            .on_press(Message::Models(Action::Close))
            .padding(4)
            .style(button::text)
    ]
    .align_y(Alignment::Center);
    let search = text_input(tr("Search models…"), &app.models.query)
        .id(SEARCH_INPUT)
        .on_input(|value| Message::Models(Action::Query(value)))
        .size(13)
        .padding(9);
    let header = row![
        search,
        button(
            text(if app.models.loading {
                tr("Loading…")
            } else {
                tr("Refresh")
            })
            .size(12)
        )
        .on_press_maybe((!app.models.loading).then_some(Message::Models(Action::Refresh)))
        .padding([8, 10])
        .style(button::text)
    ]
    .spacing(6);
    let mut list = column![].spacing(2);
    if app.is_portal() {
        list = list.push(model_button(app, portal::AUTO_MODEL, tr("Auto"), None, None));
    }
    let query = normalize(&app.models.query);
    let mut count = 0;
    for (group, models) in catalog_groups(app) {
        let label = group.map_or(tr("Default route"), |name| group_label(&app.config, name));
        let mut matches = models.into_iter().filter(|model| {
            query.is_empty() || normalize(&format!("{} {} {label}", model.id, model.name)).contains(&query)
        }).take(150 - count).peekable();
        if matches.peek().is_some() && app.config.kind == ProviderKind::CliProxyApi {
            list = list.push(container(text(label.to_owned()).size(12).font(ui::medium()).color(p.muted))
                .padding([6, 8]));
        }
        for model in matches {
            count += 1;
            list = list.push(model_button(app, &model.id, &model.name, Some(model), group));
        }
        if count == 150 { break; }
    }
    if let Some(error) = &app.models.error {
        list = list.push(text(error).size(12).color(p.muted));
    } else if app.models.loading && app.models.catalog.is_empty() {
        list = list.push(text(tr("Loading models…")).size(12).color(p.muted));
    } else if count == 0 {
        list = list.push(text(tr("No matching models.")).size(12).color(p.muted));
    }
    let mut footer = row![
        text(provider_label(app)).size(11).color(p.muted),
    ]
    .spacing(6);
    if app.config.kind.is_commandcode() {
        footer = footer.push(zdr_badge(app));
    }
    footer = footer.push(Space::new().width(Fill)).push(
        button(text(tr("Manage providers")).size(11))
            .on_press(Message::SettingsView(settings::View::Accounts))
            .padding(5)
            .style(button::text),
    );
    let footer = footer.align_y(Alignment::Center);
    container(column![head, header, scrollable(list).height(360), footer].spacing(12))
        .padding(18)
        .width(680)
        .max_width(680)
        .style(move |_| container::Style {
            background: Some(p.background.into()),
            text_color: Some(p.foreground),
            border: Border {
                color: p.border,
                width: 1.0,
                radius: 10.0.into(),
            },
            ..Default::default()
        })
        .into()
}

pub(super) const MODEL_ID_INPUT: &str = "settings-model-id";
const TEMPERATURE_INPUT: &str = "settings-model-temperature";
const MAX_OUTPUT_INPUT: &str = "settings-model-max-output";

fn model_detail_lines(model: &Model) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(limit) = model.context_length {
        lines.push(crate::tr_format!("Context: {limit} tokens", "上下文：{limit} 个词元", "上下文：{limit} 個Token"));
    }
    if let Some(limit) = model.max_output_tokens {
        lines.push(crate::tr_format!("Output limit · {limit} tokens", "输出上限 · {limit} 个词元", "輸出上限 · {limit} 個Token"));
    }
    if let Some(go) = &model.go {
        if let Some(usage) = go.monthly_usage.get("go") {
            lines.push(crate::tr_format!("OpenCode Go monthly usage weight · {usage}", "OpenCode Go 每月用量权重 · {usage}", "OpenCode Go 每月用量權重 · {usage}"));
        }
        if go.training == Some(true) {
            lines.push(tr("Data handling: this model may train on requests").into());
        }
        if go.zdr == Some(false) {
            lines.push(tr("Data handling: zero data retention is unavailable").into());
        }
        if go.limited_regions == Some(true) {
            lines.push(tr("Availability: limited regions").into());
        }
    }
    lines
}

fn shows_opencode_go_usage(kind: ProviderKind) -> bool {
    kind == ProviderKind::OpenCodeGo
}

/// Command Code has no usage/balance API; billing lives in Command Code Studio.
fn shows_commandcode_studio_note(kind: ProviderKind) -> bool {
    kind.is_commandcode()
}

/// The visible ZDR posture beside the provider label: "ZDR enforced" (accent) or "ZDR off".
fn zdr_badge<'a>(app: &'a Mercury) -> Element<'a, Message> {
    let p = ui::palette(app.dark);
    if app.models.options.zdr {
        text(tr("ZDR enforced")).size(11).color(p.accent).into()
    } else {
        text(tr("ZDR off")).size(11).color(p.muted).into()
    }
}

/// The Command Code Zero Data Retention switch. Default on; a labeled control rather than a raw
/// `x-cmd-zdr` header field, with the plain-language guarantee, cost note, and fail-closed warning.
fn zdr_control<'a>(app: &'a Mercury) -> Element<'a, Message> {
    let p = ui::palette(app.dark);
    let on = app.models.options.zdr;
    let badge = if on {
        text(tr("ZDR enforced")).size(11).color(p.accent)
    } else {
        text(tr("ZDR off")).size(11).color(p.muted)
    };
    let toggle = if app.running {
        toggler(on).size(17)
    } else {
        toggler(on).size(17).on_toggle(|_| Message::Models(Action::ToggleZdr))
    };
    column![
        row![
            text(tr("Zero Data Retention")).size(12),
            Space::new().width(Fill),
            badge,
            toggle,
        ]
        .spacing(8)
        .align_y(Alignment::Center),
        text(
            "Only route this provider's requests through upstreams that store nothing and never \
             train on your prompts. Some models cost more under ZDR, and a model with no ZDR \
             upstream will refuse the request."
        )
        .size(11)
        .color(p.muted),
    ]
    .spacing(4)
    .into()
}

fn should_push_provider_route(route_changed: bool, has_endpoint: bool) -> bool {
    route_changed && has_endpoint
}

fn should_refresh_go_usage(kind: ProviderKind, has_scope: bool) -> bool {
    kind == ProviderKind::OpenCodeGo && has_scope
}

pub(super) fn model_rows<'a>(app: &'a Mercury, compact: bool) -> Element<'a, Message> {
    let p = ui::palette(app.dark);
    let fields = responsive(move |size| {
        let stacked = compact || size.width < 460.0;
        let control_width = if stacked { Fill } else { Length::Fixed(288.0) };
        let field = |label: &'static str, control: Element<'a, Message>| -> Element<'a, Message> {
            let label = text(label).size(13).width(Fill);
            if stacked {
                column![label, control].spacing(6).into()
            } else {
                row![label, control].align_y(Alignment::Center).into()
            }
        };
        let provider = button(
            row![
                text(provider_label(app)).size(13).width(Fill),
                ui::icon("chevron-right", 11, p.muted),
            ]
            .align_y(Alignment::Center),
        )
        .on_press(Message::SettingsView(settings::View::Accounts))
        .padding([7, 10])
        .width(control_width)
        .style(move |_, status| button::Style {
            background: Some(p.ink(if status == button::Status::Hovered { 0.07 } else { 0.04 }).into()),
            text_color: p.foreground,
            border: Border {
                color: p.ink(0.1),
                width: 1.0,
                radius: 3.0.into(),
            },
            ..Default::default()
        });
        // Open the searchable model picker so large provider catalogs can be filtered.
        let model_label = if app.models.loading && app.models.catalog.is_empty() {
            tr("Loading models…").to_owned()
        } else if app.config.kind == ProviderKind::CliProxyApi {
            let route = app.models.options.provider_group.as_deref().map_or(
                tr("Default route"),
                |group| group_label(&app.config, group),
            );
            format!("{route} · {}", app.models.model_label(&app.config))
        } else {
            app.models.model_label(&app.config).to_owned()
        };
        let picker: Element<'_, Message> = button(
            row![
                text(model_label).size(13).width(Fill),
                ui::icon("chevron-down", 11, p.muted),
            ]
            .align_y(Alignment::Center),
        )
        .on_press_maybe((!app.running).then_some(Message::Models(Action::Open)))
        .padding([7, 10])
        .width(control_width)
        .style(move |_, status| button::Style {
            background: Some(p.ink(if status == button::Status::Hovered { 0.07 } else { 0.04 }).into()),
            text_color: p.foreground,
            border: Border {
                color: p.ink(0.1),
                width: 1.0,
                radius: 3.0.into(),
            },
            ..Default::default()
        })
        .into();
        let label = column![
            text(tr("Model ID")).size(13),
            text(tr("The exact ID sent to the provider.")).size(11).color(p.muted),
        ]
        .spacing(2)
        .width(Fill);
        let input = text_input(tr("Custom model ID"), &app.config.model).id(MODEL_ID_INPUT);
        let input = focus_order::editable(input, (!app.running).then_some(Message::Model))
            .size(12)
            .padding([7, 10])
            .width(Fill);
        let apply = container(
            button(text(tr("Use ID")).size(12))
                .on_press_maybe((!app.running).then_some(Message::Models(Action::ApplyProvider(false))))
                .padding([7, 12]),
        )
        .width(if stacked { Fill } else { Length::Shrink })
        .align_x(iced::alignment::Horizontal::Right);
        // Row and Column diff the same child positions, keeping the input's state on resize.
        let manual: Element<'_, Message> = if stacked {
            column![label, column![input, apply].spacing(6)]
                .spacing(6)
                .into()
        } else {
            row![
                label,
                row![input, apply].spacing(6).align_y(Alignment::Center).width(control_width),
            ]
            .spacing(12)
            .align_y(Alignment::Center)
            .into()
        };
        column![field(tr("Provider"), provider.into()), field(tr("Model"), picker), manual]
            .spacing(8)
            .into()
    })
    .height(Length::Shrink);
    let mut content = column![fields].spacing(8);
    if app.config.kind.is_commandcode() {
        content = content.push(zdr_control(app));
    }
    if shows_commandcode_studio_note(app.config.kind) {
        content = content.push(
            text(tr("Billing and usage are in Command Code Studio · https://commandcode.ai/studio"))
                .size(11)
                .color(p.muted),
        );
    }
    if let Some(model) = app.models.current_model(&app.config) {
        for line in model_detail_lines(&model) {
            content = content.push(text(line).size(11).color(p.muted));
        }
        if shows_opencode_go_usage(app.config.kind) {
            let (current, loading, can_refresh) = app.usage_display();
            content = content.push(
                row![
                    text(tr("OpenCode Go usage")).size(12),
                    Space::new().width(Fill),
                    button(text(if loading { tr("Loading…") } else { tr("Refresh") }).size(11))
                        .on_press_maybe(can_refresh.then_some(Message::Models(Action::RefreshUsage)))
                        .padding([4, 8])
                        .style(button::text),
                ]
                .align_y(Alignment::Center),
            );
            if let Some(error) = app.usage_error(current) {
                content = content.push(text(error).size(11).color(p.muted));
            } else if let Some(usage) = app.models.usage.as_ref().filter(|_| current) {
                for (label, window) in [
                    (tr("5-hour limit"), usage.rolling.as_ref()),
                    (tr("Weekly limit"), usage.weekly.as_ref()),
                    (tr("Monthly limit"), usage.monthly.as_ref()),
                ] {
                    let Some(window) = window else { continue };
                    let percent = window.percent.map_or_else(|| "—".to_owned(), |percent| format!("{percent:.0}%"));
                    let status = if window.limited() { tr("limit reached").to_owned() } else { window.status.clone().unwrap_or_else(|| "—".into()) };
                    let reset = window.resets_at.as_deref().map(|reset| crate::tr_format!(" · resets {reset}", " · 重置时间 {reset}", " · 重設時間 {reset}")).unwrap_or_default();
                    content = content.push(text(format!("{label}: {percent} · {status}{reset}")).size(11).color(p.muted));
                }
            }
        }
        if let Some(vision) = model.supports_vision {
            content = content.push(text(if vision { tr("Image input supported") } else { tr("Image input unavailable") }).size(11).color(p.muted));
        }
        if model.supports_pdf == Some(true) {
            content = content.push(text(tr("PDF input supported")).size(11).color(p.muted));
        }
        if model.supports_structured_output == Some(true) {
            content = content.push(text(tr("Structured output supported")).size(11).color(p.muted));
        }
        if model.supports("temperature") {
            content = content.push(setting_input(
                TEMPERATURE_INPUT,
                tr("Temperature"),
                tr("Default"),
                &app.models.temperature,
                Action::Temperature,
                app.running,
            ));
        }
        if model.supports("max_tokens") || model.supports("max_completion_tokens") {
            content = content.push(setting_input(
                MAX_OUTPUT_INPUT,
                tr("Maximum output tokens"),
                tr("Default"),
                &app.models.max_output,
                Action::MaxOutput,
                app.running,
            ));
        }
        if model.supports("reasoning") || model.supports("reasoning_effort") {
            let mut choices = row![text(tr("Reasoning effort")).size(12), Space::new().width(Fill)]
                .spacing(4)
                .align_y(Alignment::Center);
            let mut levels = vec![("", "Default")];
            if model.reasoning_efforts.is_empty() {
                levels.extend([("low", "Low"), ("medium", "Med"), ("high", "High")]);
            } else {
                if model.reasoning_efforts.iter().any(|level| level == "none") {
                    levels.push(("none", "Off"));
                }
                levels.extend(super::reasoning::LEVELS.into_iter().filter(|(id, _)|
                    model.reasoning_efforts.iter().any(|level| level == id)));
            }
            levels.extend(mercury_engine::models::supports_persistent_reasoning(&app.config, &model)
                .then_some(("persistent", "Persistent")));
            for (id, label) in levels {
                let active = app.models.reasoning == id;
                choices = choices.push(
                    button(text(tr(label)).size(11))
                        .on_press_maybe(
                            (!app.running).then_some(Message::Models(Action::Reasoning(id.into()))),
                        )
                        .padding([5, 8])
                        .style(move |theme, status| {
                            if active {
                                button::primary(theme, status)
                            } else {
                                button::text(theme, status)
                            }
                        }),
                );
            }
            content = content.push(choices);
        }
        if model.supports("temperature")
            || model.supports("max_tokens")
            || model.supports("max_completion_tokens")
            || model.supports("reasoning")
            || model.supports("reasoning_effort")
        {
            content = content.push(
                row![
                    button(text(tr("Reset to defaults")).size(11))
                        .on_press_maybe(
                            (!app.running).then_some(Message::Models(Action::ResetOptions))
                        )
                        .style(button::text),
                    Space::new().width(Fill),
                    button(text(tr("Save model settings")).size(12))
                        .on_press_maybe(
                            (!app.running).then_some(Message::Models(Action::SaveOptions))
                        )
                        .padding([6, 10])
                ]
                .spacing(8),
            );
        }
    }
    if let Some(error) = &app.models.error {
        content = content.push(text(error).size(12).color(p.muted));
    }
    content.into()
}
pub(super) fn builtin_api_key_provider(kind: ProviderKind, base_url: &str) -> Option<&'static str> {
    if let ProviderKind::Plugin(id) = kind {
        return Some(id.provider().name);
    }
    if kind == ProviderKind::OpenCodeGo {
        return Some("OpenCode Go");
    }
    if kind.is_commandcode() {
        return Some("Command Code");
    }
    if !kind.is_auto() {
        return None;
    }
    match url::Url::parse(base_url.trim()).ok()?.host_str()? {
        "openrouter.ai" => Some("OpenRouter"),
        "api.openai.com" => Some("OpenAI"),
        "api.anthropic.com" => Some("Anthropic"),
        "generativelanguage.googleapis.com" => Some("Google AI Studio"),
        "api.martllm.com" => Some("MartLLM"),
        "api.haryai.com" => Some("HaryAI"),
        "api.trustedrouter.com" => Some("TrustedRouter"),
        _ => None,
    }
}
fn is_generic_custom_name(name: &str) -> bool {
    let trimmed = name.trim();
    trimmed.is_empty() || trimmed == tr("Custom endpoint")
}
pub(super) fn endpoint_display_name(endpoint: &EndpointProfile) -> &str {
    if is_generic_custom_name(&endpoint.name)
        && let Some(vendor) = builtin_api_key_provider(endpoint.kind, &endpoint.base_url)
    {
        vendor
    } else {
        &endpoint.name
    }
}
pub(super) fn endpoint_row<'a>(app: &'a Mercury, endpoint: &'a EndpointProfile) -> Element<'a, Message> {
    let p = ui::palette(app.dark);
    row![
        button(
            column![
                text(endpoint_display_name(endpoint)).size(13),
                text(&endpoint.base_url).size(11).color(p.muted)
            ]
            .spacing(4)
        )
        .on_press_maybe(
            (!app.running)
                .then_some(Message::Models(Action::UseEndpoint(endpoint.id.clone())))
        )
        .padding([8, 0])
        .width(Fill)
        .style(button::text),
        text(
            // What is known about the row without asking the server: whether it is
            // the endpoint in use, and whether a key is stored for it.
            if app.models.selected_endpoint.as_deref() == Some(&endpoint.id) {
                tr("In use")
            } else if endpoint.has_key {
                tr("Key saved")
            } else {
                tr("No key")
            }
        )
        .size(11)
        .color(p.muted),
        button(text(tr("Remove")).size(11))
            .on_press_maybe((!app.running).then_some(Message::Models(
                Action::RemoveEndpoint(endpoint.id.clone())
            )))
            .padding(6)
            .style(button::text)
    ]
    .spacing(8)
    .align_y(Alignment::Center)
    .into()
}
pub(super) fn endpoint_rows(app: &Mercury) -> Element<'_, Message> {
    let mut list = column![].spacing(8);
    for endpoint in &app.models.endpoints {
        list = list.push(endpoint_row(app, endpoint));
    }
    list.into()
}
pub(super) fn unselected_endpoint_rows(app: &Mercury) -> Element<'_, Message> {
    let mut list = column![].spacing(8);
    for endpoint in &app.models.endpoints {
        if app.models.selected_endpoint.as_deref() != Some(endpoint.id.as_str()) {
            list = list.push(endpoint_row(app, endpoint));
        }
    }
    list.into()
}
pub(super) fn selected_endpoint_profile(app: &Mercury) -> Option<&EndpointProfile> {
    let selected = app.models.selected_endpoint.as_deref()?;
    app.models.endpoints.iter().find(|endpoint| endpoint.id == selected)
}
pub(super) fn provider_label(app: &Mercury) -> &str {
    if let Some(endpoint) = selected_endpoint_profile(app) {
        return endpoint_display_name(endpoint);
    }
    if app.config.kind == ProviderKind::CliProxyApi {
        "CLIProxyAPI"
    } else if app.is_portal() {
        "Nous Portal"
    } else {
        builtin_api_key_provider(app.config.kind, &app.config.base_url)
            .unwrap_or_else(|| tr("Custom endpoint"))
    }
}
fn model_button<'a>(
    app: &Mercury,
    id: &str,
    name: &str,
    model: Option<&Model>,
    group: Option<&str>,
) -> Element<'a, Message> {
    let p = ui::palette(app.dark);
    let selected = app.config.model == id && app.models.options.provider_group.as_deref() == group;
    let mut title = row![text(name.to_owned()).size(13), Space::new().width(Fill)].spacing(8);
    if model.is_some_and(|model| model.free) {
        title = title.push(text(tr("Free")).size(10).color(p.accent));
    }
    if let Some(api) = model.and_then(|model| model.recommended_api.as_deref()) {
        title = title.push(text(crate::tr_format!("native: {api}", "原生：{api}", "原生：{api}")).size(10).color(p.muted));
    }
    if selected {
        title = title.push(text("✓").size(13).color(p.accent));
    }
    let details = model
        .map(|model| {
            let mut details = model.id.clone();
            if let Some(limit) = model.context_length {
                details.push_str(&crate::tr_format!(" · {limit} context", " · 上下文 {limit}", " · 上下文 {limit}"));
            }
            if let Some(limit) = model.max_output_tokens {
                details.push_str(&crate::tr_format!(" · {limit} output", " · 输出 {limit}", " · 輸出 {limit}"));
            }
            if let Some(usage) = model.go.as_ref().and_then(|go| go.monthly_usage.get("go")) {
                details.push_str(&crate::tr_format!(" · Go usage weight {usage}", " · Go 用量权重 {usage}", " · Go 用量權重 {usage}"));
            }
            details
        })
        .unwrap_or_else(|| id.to_owned());
    button(column![title, text(details).size(10).color(p.muted)].spacing(4))
        .on_press(Message::Models(Action::Select(id.to_owned(), group.map(str::to_owned))))
        .padding([9, 10])
        .width(Fill)
        .style(move |_, status| button::Style {
            background: (selected || status == button::Status::Hovered)
                .then_some(if selected { p.secondary } else { p.card }.into()),
            text_color: p.foreground,
            border: Border {
                radius: 4.0.into(),
                ..Default::default()
            },
            ..Default::default()
        })
        .into()
}
fn setting_input<'a>(
    id: &'static str,
    label: &'static str,
    placeholder: &'static str,
    value: &'a str,
    action: fn(String) -> Action,
    running: bool,
) -> Element<'a, Message> {
    let field = text_input(placeholder, value)
        .id(id)
        .size(12)
        .padding(7)
        .width(150);
    let field = focus_order::editable(field, (!running).then_some(move |value| Message::Models(action(value))));
    row![text(label).size(12), Space::new().width(Fill), field]
        .spacing(12)
        .align_y(Alignment::Center)
        .into()
}
fn normalize(value: &str) -> String {
    value
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect()
}

fn group_label<'a>(config: &'a Config, group: &'a str) -> &'a str {
    config.cliproxyapi.as_ref().map_or_else(
        || provider_group_label(group),
        |settings| settings.group_label(group),
    )
}

fn catalog_groups(app: &Mercury) -> Vec<(Option<&str>, Vec<&Model>)> {
    let mut groups = BTreeMap::<&str, Vec<&Model>>::new();
    let mut default = Vec::new();
    for model in &app.models.catalog {
        // The Go catalog also lists decision and embedding models; the chat picker
        // only offers text chat models. Command Code's catalog carries no `type`, so keep
        // every row (future-proof for a `type` field).
        if app.config.kind == ProviderKind::OpenCodeGo && !model.is_chat() {
            continue;
        }
        for group in &model.provider_groups {
            groups.entry(group).or_default().push(model);
        }
        if !model.group_only {
            default.push(model);
        }
    }
    let mut sections: Vec<_> = groups.into_iter().map(|(group, models)| (Some(group), models)).collect();
    if !default.is_empty() {
        sections.push((None, default));
    }
    sections
}

pub(super) const SEARCH_INPUT: &str = "models-search";
const FOCUS_TARGETS: [&str; 11] = [
    super::COMPOSER_ID,
    "mercury-session-search",
    MODEL_ID_INPUT,
    TEMPERATURE_INPUT,
    MAX_OUTPUT_INPUT,
    settings::SEARCH_INPUT,
    settings::PROVIDER_MODEL_INPUT,
    settings::PROVIDER_API_KEY_INPUT,
    settings::PROVIDER_ENDPOINT_NAME_INPUT,
    settings::PROVIDER_BASE_URL_INPUT,
    "mercury-terminal-surface",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picker_title_keeps_the_ui_font_when_emphasized() {
        use iced_core::{
            layout::Limits,
            renderer::Headless,
            text::Paragraph,
            widget::{Tree, text::State},
        };
        type TitleState = State<<iced::Renderer as iced_core::text::Renderer>::Paragraph>;

        crate::interaction_tests::isolated_ui_test(|| {
            let renderer = iced::futures::executor::block_on(<iced::Renderer as Headless>::new(
                crate::appearance::UI_FONT, 16.into(), Some("tiny-skia"),
            )).unwrap();
            let mut title: Element<'_, Message> = picker_title().into();
            let mut tree = Tree::new(&title);
            let _ = title.as_widget_mut().layout(
                &mut tree, &renderer, &Limits::new(iced::Size::ZERO, iced::Size::new(680.0, 100.0)),
            );
            let font = tree.state.downcast_ref::<TitleState>().raw().font();
            assert_eq!(font.family, crate::appearance::UI_FONT.family);
            assert_eq!(font.weight, iced::font::Weight::Medium);
        });
    }

    #[test]
    fn picker_shows_cliproxyapi_group_headings_only_for_matching_listed_groups() {
        use crate::interaction_tests::element_texts;
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            app.config.kind = ProviderKind::CliProxyApi;
            app.models.catalog = vec![
                Model {
                    id: "alpha-model".into(),
                    name: "Alpha Model".into(),
                    provider_groups: vec!["team-blue".into()],
                    ..Default::default()
                },
                Model {
                    id: "beta-model".into(),
                    name: "Beta Model".into(),
                    provider_groups: vec!["team-red".into()],
                    ..Default::default()
                },
            ];
            let blue = group_label(&app.config, "team-blue").to_owned();
            let red = group_label(&app.config, "team-red").to_owned();
            let labels = element_texts(picker(&app));
            assert!(
                labels.contains(&blue),
                "a matching CLIProxyAPI group shows its heading: {labels:?}"
            );
            assert!(
                labels.contains(&red),
                "a matching CLIProxyAPI group shows its heading: {labels:?}"
            );

            app.models.query = "alpha".into();
            let labels = element_texts(picker(&app));
            assert!(
                labels.contains(&blue),
                "the matching group keeps its heading: {labels:?}"
            );
            assert!(
                !labels.contains(&red),
                "a group filtered out by the search hides its heading: {labels:?}"
            );

            app.models.query.clear();
            app.config.kind = ProviderKind::Auto;
            let labels = element_texts(picker(&app));
            assert!(
                !labels.contains(&blue),
                "another provider does not show a CLIProxyAPI group heading: {labels:?}"
            );
            assert!(
                !labels.contains(&red),
                "another provider does not show a CLIProxyAPI group heading: {labels:?}"
            );
        });
    }

    #[test]
    fn presets_keep_their_names_and_bases() {
        assert_eq!((Preset::Nous.name(), Preset::Nous.base()), ("Nous Portal", portal::INFERENCE));
        assert_eq!((Preset::OpenRouter.name(), Preset::OpenRouter.base()), ("OpenRouter", mercury_engine::OPENROUTER));
        assert_eq!((Preset::OpenAi.name(), Preset::OpenAi.base()), ("OpenAI", mercury_engine::OPENAI));
        assert_eq!((Preset::Anthropic.name(), Preset::Anthropic.base()), ("Anthropic", mercury_engine::ANTHROPIC));
        assert_eq!((Preset::GoogleAiStudio.name(), Preset::GoogleAiStudio.base()), ("Google AI Studio", mercury_engine::GOOGLE_AI_STUDIO));
        assert_eq!((Preset::MartLlm.name(), Preset::MartLlm.base()), ("MartLLM", mercury_engine::MARTLLM));
        assert_eq!((Preset::HaryAi.name(), Preset::HaryAi.base()), ("HaryAI", mercury_engine::HARYAI));
        assert_eq!((Preset::TrustedRouter.name(), Preset::TrustedRouter.base()), ("TrustedRouter", mercury_engine::TRUSTEDROUTER));
        assert_eq!((Preset::OpenCodeGo.name(), Preset::OpenCodeGo.base()), ("OpenCode Go", OPENCODE_GO));
        assert_eq!((Preset::CommandCode.name(), Preset::CommandCode.base()), ("Command Code", mercury_engine::COMMANDCODE));
        assert_eq!((Preset::Custom.name(), Preset::Custom.base()), ("", ""), "a new endpoint starts empty");
        assert_eq!((Preset::Ollama.name(), Preset::Ollama.base()), ("Ollama", "http://localhost:11434/v1"));
        assert_eq!((Preset::LmStudio.name(), Preset::LmStudio.base()), ("LM Studio", "http://localhost:1234/v1"));
        assert_eq!((Preset::LlamaCpp.name(), Preset::LlamaCpp.base()), ("llama.cpp", "http://localhost:8080/v1"));
        assert_eq!((Preset::Vllm.name(), Preset::Vllm.base()), ("vLLM", "http://localhost:8000/v1"));
        assert_eq!((Preset::CliProxyApi.name(), Preset::CliProxyApi.base()), ("CLIProxyAPI", CLIPROXYAPI));
    }

    #[test]
    fn google_ai_studio_preset_selects_api_keys_view_and_base_url() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            app.portal_connected = false;
            app.models.endpoints.clear();
            let _ = app.update(Message::Models(Action::Preset(Preset::GoogleAiStudio)));
            assert_eq!(app.settings_view, settings::View::ApiKeys);
            assert_eq!(app.config.kind, ProviderKind::Auto);
            assert_eq!(app.config.base_url, mercury_engine::GOOGLE_AI_STUDIO);
            assert_eq!(app.models.endpoint_name, "Google AI Studio");
            assert_eq!(provider_label(&app), "Google AI Studio");
        });
    }

    #[test]
    fn martllm_preset_selects_api_keys_view_and_base_url() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            app.portal_connected = false;
            app.models.endpoints.clear();
            let _ = app.update(Message::Models(Action::Preset(Preset::MartLlm)));
            assert_eq!(app.settings_view, settings::View::ApiKeys);
            assert_eq!(app.config.kind, ProviderKind::Auto);
            assert_eq!(app.config.base_url, mercury_engine::MARTLLM);
            assert_eq!(app.models.endpoint_name, "MartLLM");
            assert_eq!(provider_label(&app), "MartLLM");
        });
    }

    #[test]
    fn haryai_preset_selects_api_keys_view_and_base_url() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            app.portal_connected = false;
            app.models.endpoints.clear();
            let _ = app.update(Message::Models(Action::Preset(Preset::HaryAi)));
            assert_eq!(app.settings_view, settings::View::ApiKeys);
            assert_eq!(app.config.kind, ProviderKind::Auto);
            assert_eq!(app.config.base_url, mercury_engine::HARYAI);
            assert_eq!(app.models.endpoint_name, "HaryAI");
            assert_eq!(provider_label(&app), "HaryAI");
        });
    }

    #[test]
    fn trustedrouter_preset_selects_api_keys_view_and_base_url() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            app.portal_connected = false;
            app.models.endpoints.clear();
            let _ = app.update(Message::Models(Action::Preset(Preset::TrustedRouter)));
            assert_eq!(app.settings_view, settings::View::ApiKeys);
            assert_eq!(app.config.kind, ProviderKind::Auto);
            assert_eq!(app.config.base_url, mercury_engine::TRUSTEDROUTER);
            assert_eq!(app.models.endpoint_name, "TrustedRouter");
            assert_eq!(provider_label(&app), "TrustedRouter");
        });
    }

    #[test]
    fn model_details_report_context_limits_and_go_handling() {
        let model = Model {
            context_length: Some(1_000),
            max_output_tokens: Some(200),
            go: Some(mercury_engine::models::GoModelInfo {
                monthly_usage: std::collections::BTreeMap::from([("go".into(), 3)]),
                training: Some(true),
                zdr: Some(false),
                limited_regions: Some(true),
            }),
            ..Default::default()
        };
        assert_eq!(model_detail_lines(&model), [
            "Context: 1000 tokens",
            "Output limit · 200 tokens",
            "OpenCode Go monthly usage weight · 3",
            "Data handling: this model may train on requests",
            "Data handling: zero data retention is unavailable",
            "Availability: limited regions",
        ]);
        let quiet = Model {
            go: Some(mercury_engine::models::GoModelInfo {
                training: Some(false),
                zdr: Some(true),
                limited_regions: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(model_detail_lines(&quiet).is_empty());
        assert!(shows_opencode_go_usage(ProviderKind::OpenCodeGo));
        assert!(!shows_opencode_go_usage(ProviderKind::Auto));
    }

    #[test]
    fn a_saved_profile_route_falls_back_to_its_stored_protocol() {
        let profile = EndpointProfile {
            id: String::new(),
            name: String::new(),
            base_url: String::new(),
            model: String::new(),
            has_key: false,
            kind: ProviderKind::Auto,
            protocol: Some("messages".into()),
            native: None,
        };
        assert_eq!(saved_native_route(&profile).protocol.as_deref(), Some("messages"));
        let profile = EndpointProfile {
            protocol: Some("messages".into()),
            native: Some(mercury_engine::models::NativeRoute {
                protocol: Some("responses".into()),
                ..Default::default()
            }),
            ..profile
        };
        assert_eq!(saved_native_route(&profile).protocol.as_deref(), Some("responses"));
    }

    #[test]
    fn loading_options_keeps_a_saved_go_protocol_without_a_catalog() {
        let config = Config {
            kind: ProviderKind::OpenCodeGo,
            base_url: OPENCODE_GO.into(),
            model: "kimi-k3".into(),
            api_key: "go-fixture-key".into(),
            commandcode_env_zdr: None,
            cliproxyapi: None,
        };
        let mut state = State {
            saved: SavedOptions {
                entries: vec![OptionEntry {
                    scope: scope_for(&config.base_url, config.kind).unwrap(),
                    model: config.model.clone(),
                    kind: config.kind,
                    options: GenerationOptions {
                        api_protocol: Some("responses".into()),
                        api_base_url: Some("https://opencode.ai/inference/go/openai/v1".into()),
                        reasoning_field: Some("reasoning_content".into()),
                        ..Default::default()
                    },
                    endpoint: None,
                }],
            },
            ..Default::default()
        };
        state.load_options(&config);
        assert_eq!(state.options.api_protocol.as_deref(), Some("responses"));
        assert_eq!(state.options.api_base_url.as_deref(), Some("https://opencode.ai/inference/go/openai/v1"));
        assert_eq!(state.options.reasoning_field.as_deref(), Some("reasoning_content"));
    }

    #[test]
    fn opening_a_go_endpoint_restores_its_saved_native_route() {
        crate::interaction_tests::isolated_ui_test(|| {
            let directory = crate::Session::default_dir().unwrap().join("providers");
            std::fs::create_dir_all(&directory).unwrap();
            let vault = EndpointStore::open(&directory).unwrap();
            let mut config = Config {
                kind: ProviderKind::OpenCodeGo,
                base_url: OPENCODE_GO.into(),
                model: "kimi-k3".into(),
                api_key: "go-fixture-key".into(),
                commandcode_env_zdr: None,
                cliproxyapi: None,
            };
            let saved = vault.save(None, "OpenCode Go", &config).unwrap();
            vault.set_route(&saved.id, Some(&mercury_engine::models::NativeRoute {
                protocol: Some("responses".into()),
                base_url: Some("https://opencode.ai/inference/go/openai/v1".into()),
                reasoning_field: Some("reasoning_content".into()),
                ..Default::default()
            })).unwrap();
            let state = State::open(&mut config, Some(&saved.id));
            assert_eq!(state.selected_endpoint.as_deref(), Some(saved.id.as_str()));
            assert_eq!(state.options.api_protocol.as_deref(), Some("responses"));
            assert_eq!(state.options.api_base_url.as_deref(), Some("https://opencode.ai/inference/go/openai/v1"));
            assert_eq!(state.options.reasoning_field.as_deref(), Some("reasoning_content"));
        });
    }

    #[test]
    fn a_saved_cliproxyapi_endpoint_keeps_its_kind_and_own_key() {
        let dir = tempfile::tempdir().unwrap();
        let vault = EndpointStore::open(dir.path()).unwrap();
        let mut config = Config {
            base_url: CLIPROXYAPI.into(),
            model: "fixture-model".into(),
            api_key: "custom-fixture-key".into(),
            kind: ProviderKind::Auto,
            commandcode_env_zdr: None,
            cliproxyapi: None,
        };
        let custom = vault.save(Some("custom"), "Custom", &config).unwrap();
        config.kind = ProviderKind::CliProxyApi;
        config.api_key = "proxy-fixture-key".into();
        let proxy = vault.save(Some("proxy"), "CLIProxyAPI", &config).unwrap();
        assert_eq!(vault.config(&proxy.id).unwrap().kind, ProviderKind::CliProxyApi);
        config.api_key.clear();
        let endpoints = vault.list().unwrap();
        let restored = restore_endpoint(&vault, &endpoints, &mut config, Some(&custom.id)).unwrap().unwrap();
        assert_eq!(restored.id, proxy.id);
        assert_eq!(config.api_key, "proxy-fixture-key");
    }

    #[test]
    fn a_restart_keeps_the_chosen_key_when_two_share_a_url() {
        let dir = tempfile::tempdir().unwrap();
        let vault = EndpointStore::open(dir.path()).unwrap();
        let url = "https://api.example.com/v1";
        let key = |api_key: &str| Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: url.into(), model: "m".into(), api_key: api_key.into() };
        vault.save(None, "Personal", &key("personal-fixture-key")).unwrap();
        let work = vault.save(None, "Work", &key("work-fixture-key")).unwrap();
        let endpoints = vault.list().unwrap();

        let mut config = key("");
        let restored = restore_endpoint(&vault, &endpoints, &mut config, Some(&work.id)).unwrap().unwrap();
        assert_eq!((restored.name.as_str(), config.api_key.as_str()), ("Work", "work-fixture-key"));

        // Without a remembered choice, or with one for another URL, the first match is used.
        for remembered in [None, Some("endpoint-gone")] {
            let mut config = key("");
            let restored = restore_endpoint(&vault, &endpoints, &mut config, remembered).unwrap().unwrap();
            assert_eq!((restored.name.as_str(), config.api_key.as_str()), ("Personal", "personal-fixture-key"));
        }
        // A chosen account sign-in is not swapped for a saved key with the same URL.
        let account = mercury_engine::accounts::CATALOG.iter().find(|a| mercury_engine::accounts::for_base_url(a.base_url).is_some()).unwrap();
        vault.save(None, "Shared", &Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: account.base_url.into(), model: "m".into(), api_key: "shared-fixture-key".into() }).unwrap();
        let endpoints = vault.list().unwrap();
        let mut config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: account.base_url.into(), model: "m".into(), api_key: String::new() };
        assert!(restore_endpoint(&vault, &endpoints, &mut config, Some(&account_choice(account.id))).unwrap().is_none());
        assert!(config.api_key.is_empty(), "the account authenticates, not the saved key");
        // An explicit key is never replaced.
        let mut config = key("explicit-fixture-key");
        restore_endpoint(&vault, &endpoints, &mut config, Some(&work.id)).unwrap();
        assert_eq!(config.api_key, "explicit-fixture-key");
    }
    #[test]
    fn go_model_options_take_the_native_protocol_from_the_catalog() {
        let mut state = State::default();
        state.catalog = vec![Model {
            id: "kimi-k3".into(),
            name: "Kimi K3".into(),
            recommended_api: Some("responses".into()),
            reasoning_efforts: vec!["low".into(), "high".into()],
            api: std::collections::BTreeMap::from([(
                "responses".into(),
                mercury_engine::models::ModelApi {
                    base_url: Some("https://opencode.ai/inference/go/openai/v1".into()),
                    compatibility: mercury_engine::models::ModelCompatibility {
                        reasoning_field: Some("reasoning_content".into()),
                    },
                },
            )]),
            ..Default::default()
        }];
        state.load_options(&Config {
            base_url: OPENCODE_GO.into(),
            model: "kimi-k3".into(),
            api_key: "go-fixture-key".into(),
            kind: ProviderKind::OpenCodeGo,
            commandcode_env_zdr: None,
            cliproxyapi: None,
        });
        assert_eq!(state.options.api_protocol.as_deref(), Some("responses"));
        assert_eq!(state.options.api_base_url.as_deref(), Some("https://opencode.ai/inference/go/openai/v1"));
        assert_eq!(state.options.reasoning_field.as_deref(), Some("reasoning_content"));
        assert_eq!(state.options.reasoning_efforts, ["low", "high"]);
    }

    #[test]
    fn saved_options_and_endpoints_keep_the_opencode_go_kind() {
        let saved = SavedOptions {
            entries: vec![OptionEntry {
                scope: "https://opencode.ai/inference/go".into(),
                model: "kimi-k3".into(),
                kind: ProviderKind::OpenCodeGo,
                options: GenerationOptions {
                    api_protocol: Some("responses".into()),
                    api_base_url: Some("https://opencode.ai/inference/go/openai/v1".into()),
                    reasoning_field: Some("reasoning_content".into()),
                    reasoning_efforts: vec!["low".into(), "high".into()],
                    ..Default::default()
                },
                endpoint: None,
            }],
        };
        let encoded = serde_json::to_string(&saved).unwrap();
        assert!(encoded.contains("\"opencode_go\""));
        assert!(encoded.contains("\"responses\""));
        let restored: SavedOptions = serde_json::from_str(&encoded).unwrap();
        assert_eq!(restored.entries[0].kind, ProviderKind::OpenCodeGo);
        assert_eq!(restored.entries[0].options.api_protocol.as_deref(), Some("responses"));
        assert_eq!(restored.entries[0].options.api_base_url.as_deref(), Some("https://opencode.ai/inference/go/openai/v1"));

        let dir = tempfile::tempdir().unwrap();
        let vault = EndpointStore::open(dir.path()).unwrap();
        let config = Config {
            base_url: OPENCODE_GO.into(),
            model: "kimi-k3".into(),
            api_key: "go-fixture-key".into(),
            kind: ProviderKind::OpenCodeGo,
            commandcode_env_zdr: None,
            cliproxyapi: None,
        };
        let saved = vault.save(None, "OpenCode Go", &config).unwrap();
        vault.set_route(&saved.id, Some(&mercury_engine::models::NativeRoute {
            protocol: Some("messages".into()),
            base_url: Some("https://opencode.ai/inference/go/anthropic/v1".into()),
            reasoning_field: Some("reasoning_content".into()),
            reasoning_efforts: vec!["low".into(), "high".into()],
            ..Default::default()
        })).unwrap();
        let profile = vault.list().unwrap().into_iter().find(|profile| profile.id == saved.id).unwrap();
        assert_eq!(profile.protocol.as_deref(), Some("messages"));
        let native = profile.native.expect("native route");
        assert_eq!(native.base_url.as_deref(), Some("https://opencode.ai/inference/go/anthropic/v1"));
        assert_eq!(native.reasoning_field.as_deref(), Some("reasoning_content"));
        assert_eq!(native.reasoning_efforts, ["low", "high"]);
        assert_eq!(
            vault.native_route(&saved.id).unwrap().unwrap().protocol.as_deref(),
            Some("messages")
        );
        let loaded = vault.config(&saved.id).unwrap();
        assert_eq!(loaded.kind, ProviderKind::OpenCodeGo);
        assert_eq!(scope_for(&loaded.base_url, loaded.kind).unwrap(), "https://opencode.ai/inference/go");
    }

    #[test]
    fn remote_provider_payload_carries_the_whole_go_native_route() {
        let config = Config {
            base_url: OPENCODE_GO.into(),
            model: "kimi-k3".into(),
            api_key: "go-fixture-key".into(),
            kind: ProviderKind::OpenCodeGo,
            commandcode_env_zdr: None,
            cliproxyapi: None,
        };
        let options = GenerationOptions {
            api_protocol: Some("messages".into()),
            api_base_url: Some("https://opencode.ai/inference/go/anthropic/v1".into()),
            reasoning_field: Some("reasoning_content".into()),
            reasoning_efforts: vec!["low".into(), "high".into()],
            ..Default::default()
        };
        let body = remote_provider_payload(&config, &options);
        assert_eq!(body["kind"], "opencode_go");
        assert_eq!(body["protocol"], "messages");
        assert_eq!(body["api_base_url"], "https://opencode.ai/inference/go/anthropic/v1");
        assert_eq!(body["reasoning_field"], "reasoning_content");
        assert_eq!(body["reasoning_efforts"], serde_json::json!(["low", "high"]));

        let generic = remote_provider_payload(
            &Config { kind: ProviderKind::Auto, ..config },
            &options,
        );
        assert!(generic.get("protocol").is_none());
        assert!(generic.get("api_base_url").is_none());
        assert!(generic.get("reasoning_field").is_none());
        assert!(generic.get("reasoning_efforts").is_none());
    }

    fn go_config(model: &str) -> Config {
        Config {
            kind: ProviderKind::OpenCodeGo,
            base_url: OPENCODE_GO.into(),
            model: model.into(),
            api_key: "go-fixture-key".into(),
            commandcode_env_zdr: None,
            cliproxyapi: None,
        }
    }

    fn endpoint_profile(id: &str, name: &str, kind: ProviderKind) -> EndpointProfile {
        EndpointProfile {
            id: id.into(),
            name: name.into(),
            base_url: String::new(),
            model: String::new(),
            has_key: false,
            kind,
            protocol: None,
            native: None,
        }
    }

    fn route_model(id: &str, protocol: &str, groups: &[&str]) -> Model {
        Model {
            id: id.into(),
            recommended_api: Some(protocol.into()),
            api: BTreeMap::from([(protocol.into(), mercury_engine::models::ModelApi {
                base_url: Some("https://opencode.ai/inference/go/openai/v1".into()),
                ..Default::default()
            })]),
            reasoning_efforts: vec!["low".into(), "high".into()],
            provider_groups: groups.iter().map(|group| (*group).to_owned()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn provider_label_names_the_selected_endpoint_and_kind() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            app.models.selected_endpoint = None;
            app.portal_connected = false;
            app.config.kind = ProviderKind::OpenCodeGo;
            app.config.base_url = OPENCODE_GO.into();
            assert_eq!(provider_label(&app), "OpenCode Go");
            app.config.kind = ProviderKind::CliProxyApi;
            assert_eq!(provider_label(&app), "CLIProxyAPI");
            app.config.kind = ProviderKind::Auto;
            for (base, label) in [
                ("https://openrouter.ai/api/v1", "OpenRouter"),
                ("https://api.openai.com/v1", "OpenAI"),
                ("https://api.anthropic.com/v1", "Anthropic"),
                ("https://generativelanguage.googleapis.com/v1beta/openai", "Google AI Studio"),
                ("https://api.martllm.com/v1", "MartLLM"),
                ("https://api.haryai.com/v1", "HaryAI"),
                ("https://api.trustedrouter.com/v1", "TrustedRouter"),
                ("https://example.test/v1", "Custom endpoint"),
            ] {
                app.config.base_url = base.into();
                assert_eq!(provider_label(&app), label);
            }
            app.models.endpoints = vec![endpoint_profile("saved", "Team gateway", ProviderKind::Auto)];
            app.models.selected_endpoint = Some("saved".into());
            assert_eq!(provider_label(&app), "Team gateway");
        });
    }

    #[test]
    fn builtin_provider_detection_upgrades_stale_custom_endpoint_names() {
        assert_eq!(builtin_api_key_provider(ProviderKind::OpenCodeGo, OPENCODE_GO), Some("OpenCode Go"));
        assert_eq!(builtin_api_key_provider(ProviderKind::CommandCode, mercury_engine::COMMANDCODE), Some("Command Code"));
        assert_eq!(builtin_api_key_provider(ProviderKind::CliProxyApi, CLIPROXYAPI), None);
        assert_eq!(
            builtin_api_key_provider(ProviderKind::Auto, "https://generativelanguage.googleapis.com/v1beta/openai/"),
            Some("Google AI Studio")
        );
        assert_eq!(
            builtin_api_key_provider(ProviderKind::Auto, "https://evil.example/generativelanguage.googleapis.com"),
            None
        );

        let mut legacy = endpoint_profile("g1", "Custom endpoint", ProviderKind::Auto);
        legacy.base_url = mercury_engine::GOOGLE_AI_STUDIO.into();
        assert_eq!(endpoint_display_name(&legacy), "Google AI Studio");
        legacy.name = "  ".into();
        assert_eq!(endpoint_display_name(&legacy), "Google AI Studio");
        legacy.name = "Work Gemini".into();
        assert_eq!(endpoint_display_name(&legacy), "Work Gemini");

        let mut custom = endpoint_profile("c1", "Custom endpoint", ProviderKind::Auto);
        custom.base_url = "https://example.test/v1".into();
        assert_eq!(endpoint_display_name(&custom), "Custom endpoint");
    }

    #[test]
    fn google_ai_studio_preset_upgrades_legacy_saved_custom_endpoint_name() {
        crate::interaction_tests::isolated_ui_test(|| {
            let dir = tempfile::tempdir().unwrap();
            let vault = EndpointStore::open(&dir.path().join("providers")).unwrap();
            let config = Config {
                kind: ProviderKind::Auto,
                base_url: mercury_engine::GOOGLE_AI_STUDIO.into(),
                model: "models/gemini-2.5-pro".into(),
                api_key: "sk-gemini-test".into(),
                ..Default::default()
            };
            let saved = vault.save(None, "Custom endpoint", &config).unwrap();

            let (mut app, _) = crate::Mercury::new();
            app.portal_connected = false;
            app.models.endpoints = vault.list().unwrap();
            app.models.vault = Some(vault);

            let _ = app.update(Message::Models(Action::Preset(Preset::GoogleAiStudio)));
            assert_eq!(app.models.selected_endpoint.as_deref(), Some(saved.id.as_str()));
            assert_eq!(app.models.endpoint_name, "Google AI Studio");
            assert_eq!(provider_label(&app), "Google AI Studio");
        });
    }

    #[test]
    fn catalog_groups_keep_chat_models_and_group_only_rows() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            app.config.kind = ProviderKind::OpenCodeGo;
            app.models.catalog = vec![
                Model { id: "chat".into(), provider_groups: vec!["team".into()], ..Default::default() },
                Model { id: "embed".into(), model_type: Some("embedding".into()), provider_groups: vec!["team".into()], ..Default::default() },
                Model { id: "group-only".into(), provider_groups: vec!["team".into()], group_only: true, ..Default::default() },
            ];
            let groups = catalog_groups(&app);
            let team = groups.iter().find(|(group, _)| *group == Some("team")).unwrap();
            assert_eq!(team.1.iter().map(|model| model.id.as_str()).collect::<Vec<_>>(), ["chat", "group-only"]);
            let default = groups.iter().find(|(group, _)| group.is_none()).unwrap();
            assert_eq!(default.1.iter().map(|model| model.id.as_str()).collect::<Vec<_>>(), ["chat"]);

            app.config.kind = ProviderKind::Auto;
            let groups = catalog_groups(&app);
            let team = groups.iter().find(|(group, _)| *group == Some("team")).unwrap();
            assert!(team.1.iter().any(|model| model.id == "embed"), "a non-Go catalog keeps its non-chat rows");
            let default = groups.iter().find(|(group, _)| group.is_none()).unwrap();
            assert!(default.1.iter().any(|model| model.id == "embed"));
        });
    }

    #[test]
    fn a_loaded_catalog_takes_the_go_route_and_records_it() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            app.config = go_config("kimi-k3");
            let directory = tempfile::tempdir().unwrap();
            let vault = EndpointStore::open(directory.path()).unwrap();
            let saved = vault.save(None, "Go", &app.config).unwrap();
            app.models.selected_endpoint = Some(saved.id.clone());
            app.models.vault = Some(vault.clone());
            let source = scope_for(&app.config.base_url, app.config.kind).unwrap();
            let request = CatalogRequest { generation: app.models.generation, scope: source.clone(), owner: app.catalog_owner() };
            let _ = app.update(Message::Models(Action::Loaded(
                request,
                Ok((source, vec![route_model("other", "messages", &[]), route_model("kimi-k3", "responses", &[])])),
            )));
            assert_eq!(app.models.catalog.len(), 2);
            assert_eq!(app.usage_display(), (true, true, false));
            assert_eq!(app.models.options.api_protocol.as_deref(), Some("responses"));
            assert_eq!(app.models.options.api_base_url.as_deref(), Some("https://opencode.ai/inference/go/openai/v1"));
            assert_eq!(app.models.options.reasoning_efforts, ["low", "high"]);
            let route = vault.native_route(&saved.id).unwrap().unwrap();
            assert_eq!(route.protocol.as_deref(), Some("responses"));
            assert_eq!(route.base_url.as_deref(), Some("https://opencode.ai/inference/go/openai/v1"));
        });
    }

    #[test]
    fn a_loaded_non_go_catalog_does_not_take_a_native_route() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            app.config = Config { kind: ProviderKind::Auto, base_url: "https://example.test/v1".into(), model: "kimi-k3".into(), api_key: "fixture-key".into(), commandcode_env_zdr: None, cliproxyapi: None };
            let source = scope_for(&app.config.base_url, app.config.kind).unwrap();
            let request = CatalogRequest { generation: app.models.generation, scope: source.clone(), owner: app.catalog_owner() };
            let _ = app.update(Message::Models(Action::Loaded(
                request,
                Ok((source, vec![route_model("kimi-k3", "responses", &[])])),
            )));
            assert_eq!(app.models.options.api_protocol, None);
        });
    }

    #[test]
    fn selecting_a_grouped_go_model_takes_its_native_route() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            app.config = go_config("other");
            app.models.catalog = vec![
                route_model("kimi-k3", "responses", &["team"]),
                route_model("other", "messages", &["team"]),
            ];
            let _ = app.update(Message::Models(Action::Select("kimi-k3".into(), Some("team".into()))));
            assert_eq!(app.config.model, "kimi-k3");
            assert_eq!(app.models.options.provider_group.as_deref(), Some("team"));
            assert_eq!(app.models.options.api_protocol.as_deref(), Some("responses"));
        });
    }

    #[test]
    fn selecting_a_go_model_without_a_group_uses_that_models_route() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            app.config = go_config("wanted");
            app.models.catalog = vec![
                route_model("other", "messages", &[]),
                route_model("wanted", "responses", &[]),
            ];
            let _ = app.update(Message::Models(Action::Select("wanted".into(), None)));
            assert_eq!(app.config.model, "wanted");
            assert_eq!(app.models.options.api_protocol.as_deref(), Some("responses"));
        });
    }

    #[test]
    fn selecting_a_model_outside_go_keeps_the_saved_route() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            app.config = Config { kind: ProviderKind::Auto, base_url: "https://example.test/v1".into(), model: "other".into(), api_key: "fixture-key".into(), commandcode_env_zdr: None, cliproxyapi: None };
            app.models.catalog = vec![route_model("kimi-k3", "responses", &[])];
            let _ = app.update(Message::Models(Action::Select("kimi-k3".into(), None)));
            assert_eq!(app.models.options.api_protocol, None);
        });
    }

    #[test]
    fn only_a_listed_model_or_the_portals_auto_can_be_picked() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            let pick = |app: &mut crate::Mercury, id: &str, group: Option<&str>| {
                let _ = app.update(Message::Models(Action::Select(id.into(), group.map(str::to_owned))));
                app.config.model.clone()
            };
            app.config = Config { kind: ProviderKind::Auto, base_url: "https://example.test/v1".into(), model: "other".into(), api_key: "fixture-key".into(), commandcode_env_zdr: None, cliproxyapi: None };
            app.models.catalog = vec![route_model("kimi-k3", "responses", &[])];
            assert_eq!(pick(&mut app, "unlisted", None), "other");
            assert_eq!(pick(&mut app, "kimi-k3", Some("team")), "other", "the model is not in that group");
            assert_eq!(pick(&mut app, portal::AUTO_MODEL, None), "other", "Auto belongs to the portal");
            assert_eq!(pick(&mut app, "kimi-k3", None), "kimi-k3");

            app.config = Config { model: "seed".into(), ..app.portal_config() };
            assert!(app.is_portal());
            app.models.catalog.clear();
            assert_eq!(pick(&mut app, "unlisted", None), "seed");
            assert_eq!(pick(&mut app, portal::AUTO_MODEL, Some("team")), "seed", "Auto has no group");
            assert_eq!(pick(&mut app, portal::AUTO_MODEL, None), portal::AUTO_MODEL);
        });
    }

    #[test]
    fn model_provider_preset_requires_an_explicit_key_and_model() {
        crate::interaction_tests::isolated_ui_test(|| {
            mercury_gateway::register_model_providers().unwrap();
            let id = mercury_engine::model_provider::PluginId::lookup("claude-api").unwrap();
            let (mut app, _) = crate::Mercury::new();
            app.config.api_key = "other-provider".into();
            let _ = app.update(Message::Models(Action::Preset(Preset::Plugin(id))));
            assert_eq!(app.config.kind, ProviderKind::Plugin(id));
            assert_eq!(app.config.base_url, mercury_engine::ANTHROPIC);
            assert_eq!(app.models.endpoint_name, "Claude API (paid)");
            assert!(app.config.api_key.is_empty());
            assert!(app.config.model.is_empty());
            assert_eq!(app.settings_view, settings::View::ApiKeys);
            let directory = tempfile::tempdir().unwrap();
            let vault = EndpointStore::open(directory.path()).unwrap();
            app.config.model = "claude-fixture".into();
            app.config.api_key = "sk-ant-api03-fixture".into();
            let old = Config { kind: ProviderKind::Auto, api_key: "old-key".into(), ..app.config.clone() };
            let legacy = vault.save(None, "Anthropic", &old).unwrap();
            let saved = vault.save(None, "Claude API", &app.config).unwrap();
            let endpoints = vault.list().unwrap();
            let mut restored = Config { api_key: String::new(), ..app.config.clone() };
            let profile = restore_endpoint(&vault, &endpoints, &mut restored, Some(&legacy.id)).unwrap().unwrap();
            assert_eq!(profile.id, saved.id);
            assert_eq!(restored.api_key, "sk-ant-api03-fixture");
            assert_eq!(restored.kind, ProviderKind::Plugin(id));
            assert_eq!(vault.config(&legacy.id).unwrap().api_key, "old-key");
        });
    }

    #[test]
    fn presets_choose_their_provider_kind() {
        crate::interaction_tests::isolated_ui_test(|| {
            for (preset, kind) in [
                (Preset::CliProxyApi, ProviderKind::CliProxyApi),
                (Preset::OpenCodeGo, ProviderKind::OpenCodeGo),
                (Preset::CommandCode, ProviderKind::CommandCode),
                (Preset::Custom, ProviderKind::Auto),
                (Preset::Ollama, ProviderKind::Auto),
                (Preset::Vllm, ProviderKind::Auto),
            ] {
                let (mut app, _) = crate::Mercury::new();
                let _ = app.update(Message::Models(Action::Preset(preset)));
                assert_eq!(app.config.kind, kind, "{preset:?}");
            }
        });
    }

    #[test]
    fn a_preset_changes_nothing_while_a_turn_is_running() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            app.config = Config { kind: ProviderKind::Auto, base_url: "https://example.test/v1".into(), model: "other".into(), api_key: "fixture-key".into(), commandcode_env_zdr: None, cliproxyapi: None };
            let (config, screen, view) = (app.config.clone(), app.screen, app.settings_view);
            app.running = true;
            let _ = app.update(Message::Models(Action::Preset(Preset::Ollama)));
            assert!(app.config == config);
            assert!(app.screen == screen && app.settings_view == view);
            app.running = false;
            let _ = app.update(Message::Models(Action::Preset(Preset::Ollama)));
            assert!(app.config != config);
        });
    }

    #[test]
    fn a_new_custom_endpoint_starts_empty_whatever_was_in_use() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            // Another vendor's endpoint is in use, with its name, address, model and key.
            let _ = app.update(Message::Models(Action::Preset(Preset::CommandCode)));
            app.config.api_key = "vendor-key".into();
            app.config.model = "vendor-model".into();
            app.models.selected_endpoint = Some("saved".into());

            let _ = app.update(Message::Models(Action::Preset(Preset::Custom)));
            assert_eq!(app.settings_view, settings::View::CustomEndpoints);
            assert_eq!(app.config.kind, ProviderKind::Auto);
            assert_eq!((app.config.base_url.as_str(), app.config.model.as_str(), app.config.api_key.as_str()), ("", "", ""));
            assert_eq!(app.models.endpoint_name, "");
            assert_eq!(app.models.selected_endpoint, None, "saving it adds an endpoint instead of replacing one");
            assert_eq!(app.models.listed_models(&app.config), None, "an empty address has not answered");
            // Saving it as it stands is refused in the form, not later in a chat.
            let _ = app.update(Message::Models(Action::SaveEndpoint));
            assert!(app.models.error.is_some());
            assert!(app.models.endpoints.is_empty());

            // A named server fills in its documented address and nothing else.
            let _ = app.update(Message::Models(Action::Preset(Preset::LmStudio)));
            assert_eq!((app.models.endpoint_name.as_str(), app.config.base_url.as_str()), ("LM Studio", "http://localhost:1234/v1"));
            assert_eq!((app.config.model.as_str(), app.config.api_key.as_str()), ("", ""));
        });
    }

    #[test]
    fn a_tested_address_reports_its_models_only_for_the_address_in_the_form() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            let _ = app.update(Message::Models(Action::Preset(Preset::Ollama)));
            assert_eq!(app.models.listed_models(&app.config), None);
            let _ = app.update(Message::Models(Action::Refresh));
            assert!(app.models.loading);
            let request = app.catalog_request();
            let endpoint = scope_for(&app.config.base_url, app.config.kind).unwrap();
            let models = vec![route_model("llama3", "chat-completions", &[]), route_model("qwen3", "chat-completions", &[])];
            let _ = app.update(Message::Models(Action::Loaded(request, Ok((endpoint, models)))));
            assert!(!app.models.loading);
            assert_eq!(app.models.listed_models(&app.config), Some(2));
            // Typing another address is another endpoint that has not answered yet.
            app.config.base_url = "http://localhost:9999/v1".into();
            assert_eq!(app.models.listed_models(&app.config), None);
        });
    }

    #[test]
    fn testing_and_choosing_in_the_endpoint_form_save_nothing_until_save() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            let directory = tempfile::tempdir().unwrap();
            let vault = EndpointStore::open(directory.path()).unwrap();
            app.models.vault = Some(vault.clone());
            let preferences = || std::fs::read(crate::Preferences::path().unwrap()).ok();
            // A working provider is in use before the form opens.
            app.config = Config { kind: ProviderKind::Auto, base_url: "http://127.0.0.1:2/v1".into(), model: "active-before-form".into(), api_key: "active-key".into(), commandcode_env_zdr: None, cliproxyapi: None };
            app.models.selected_endpoint = None;
            app.models.endpoint_name = "Working".into();
            app.models.options = GenerationOptions { max_output_tokens: Some(321), ..Default::default() };
            // What the next local send takes: `submit` clones these two.
            let in_use = |app: &crate::Mercury| (app.config.base_url.clone(), app.config.model.clone(), app.config.api_key.clone(), app.models.options.max_output_tokens);
            let working = in_use(&app);
            let models = vec![route_model("llama3", "chat-completions", &[]), route_model("qwen3", "chat-completions", &[])];
            let test_and_choose = |app: &mut crate::Mercury| {
                let _ = app.update(Message::Models(Action::Preset(Preset::Custom)));
                let _ = app.update(Message::BaseUrl("http://127.0.0.1:1/v1".into()));
                let _ = app.update(Message::ApiKey("fixture-key".into()));
                let _ = app.update(Message::Models(Action::Refresh));
                let request = app.catalog_request();
                let endpoint = scope_for(&app.config.base_url, app.config.kind).unwrap();
                let _ = app.update(Message::Models(Action::Loaded(request, Ok((endpoint, models.clone())))));
                let _ = app.update(Message::Models(Action::Open));
                let _ = app.update(Message::Models(Action::Select("qwen3".into(), None)));
                assert_eq!(app.config.model, "qwen3", "the pick fills the form in");
                assert!(!app.models.picker);
            };
            let saved = preferences();

            // Test connection lists the models, and Choose model picks one of them. Nothing is
            // stored: no endpoint, no key, no model options and no saved model.
            test_and_choose(&mut app);
            assert!(vault.list().unwrap().is_empty());
            assert_eq!(app.models.selected_endpoint, None);
            assert!(app.models.saved.entries.is_empty());
            assert_eq!(preferences(), saved);

            // Leaving without saving puts the working provider back, so the next message is not
            // sent to an address that was only tested.
            let _ = app.update(Message::Navigate(Screen::Chat));
            assert_eq!(in_use(&app), working);
            assert_eq!((app.models.selected_endpoint.as_deref(), app.models.endpoint_name.as_str()), (None, "Working"));
            assert_eq!(app.models.listed_models(&app.config), None, "the tested list belongs to the other address");
            assert!(vault.list().unwrap().is_empty());
            assert_eq!(preferences(), saved);

            // Another settings page is leaving too.
            test_and_choose(&mut app);
            let _ = app.update(Message::SettingsView(settings::View::ApiKeys));
            assert_eq!(in_use(&app), working);

            // Save stores the endpoint, once, and it stays in use after leaving.
            test_and_choose(&mut app);
            let _ = app.update(Message::Models(Action::SaveEndpoint));
            assert!(app.models.error.is_none(), "{:?}", app.models.error);
            let stored = vault.list().unwrap();
            assert_eq!(stored.len(), 1);
            assert_eq!(vault.config(&stored[0].id).unwrap().model, "qwen3");
            assert_ne!(preferences(), saved);
            // Typing over the saved form and leaving returns to what was saved.
            let _ = app.update(Message::Model("typed-after-save".into()));
            let _ = app.update(Message::Navigate(Screen::Chat));
            assert_eq!((app.config.base_url.as_str(), app.config.model.as_str(), app.config.api_key.as_str()), ("http://127.0.0.1:1/v1", "qwen3", "fixture-key"));
            assert_eq!(app.models.selected_endpoint.as_deref(), Some(stored[0].id.as_str()));

            // The picker anywhere else still makes its pick the model in use at once.
            app.models.catalog = models.clone();
            let _ = app.update(Message::Models(Action::Open));
            let _ = app.update(Message::Models(Action::Select("llama3".into(), None)));
            assert_eq!(vault.config(&stored[0].id).unwrap().model, "llama3");
            assert_eq!(vault.list().unwrap().len(), 1);
        });
    }

    #[test]
    fn a_removed_endpoint_does_not_come_back_when_the_form_is_left() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            let directory = tempfile::tempdir().unwrap();
            let vault = EndpointStore::open(directory.path()).unwrap();
            app.models.vault = Some(vault.clone());
            let fill_and_save = |app: &mut crate::Mercury| {
                let _ = app.update(Message::Models(Action::Preset(Preset::Custom)));
                let _ = app.update(Message::BaseUrl("http://127.0.0.1:1/v1".into()));
                let _ = app.update(Message::ApiKey("removed-key".into()));
                let _ = app.update(Message::Model("qwen3".into()));
                let _ = app.update(Message::Models(Action::SaveEndpoint));
                assert!(app.models.error.is_none(), "{:?}", app.models.error);
                app.models.selected_endpoint.clone().expect("saving selects the endpoint")
            };
            let disconnected = |app: &crate::Mercury| {
                assert!(vault.list().unwrap().is_empty());
                assert_eq!(app.models.selected_endpoint, None);
                assert_eq!(app.config.api_key, "", "the removed key is not what the next message is sent with");
                assert!(app.config.cliproxyapi.is_none());
            };

            // Save an endpoint, remove it from the same form, then leave.
            let id = fill_and_save(&mut app);
            let _ = app.update(Message::Models(Action::RemoveEndpoint(id)));
            disconnected(&app);
            let _ = app.update(Message::Navigate(Screen::Chat));
            disconnected(&app);

            // The endpoint in use is removed while a different, unsaved draft is in the form.
            let id = fill_and_save(&mut app);
            let _ = app.update(Message::Navigate(Screen::Chat));
            let _ = app.update(Message::Models(Action::Preset(Preset::Custom)));
            let _ = app.update(Message::BaseUrl("http://127.0.0.1:3/v1".into()));
            let _ = app.update(Message::ApiKey("draft-key".into()));
            let _ = app.update(Message::Models(Action::RemoveEndpoint(id)));
            assert!(vault.list().unwrap().is_empty());
            assert_eq!(app.config.api_key, "draft-key", "the draft in the form is another endpoint");
            let _ = app.update(Message::Navigate(Screen::Chat));
            disconnected(&app);
            assert_eq!((app.config.base_url.as_str(), app.config.model.as_str()), ("http://127.0.0.1:1/v1", "qwen3"), "the address and model stay, as when it is removed while in use");

            // Removing some other endpoint leaves the held provider and its key alone.
            let id = fill_and_save(&mut app);
            let other = vault.save(None, "Other", &Config { base_url: "http://127.0.0.1:4/v1".into(), ..app.config.clone() }).unwrap();
            let _ = app.update(Message::Navigate(Screen::Chat));
            let _ = app.update(Message::Models(Action::Preset(Preset::Custom)));
            let _ = app.update(Message::Models(Action::RemoveEndpoint(other.id)));
            let _ = app.update(Message::Navigate(Screen::Chat));
            assert_eq!((app.models.selected_endpoint.as_deref(), app.config.api_key.as_str()), (Some(id.as_str()), "removed-key"));
        });
    }

    #[test]
    fn testing_a_saved_endpoint_in_the_form_leaves_its_route_and_the_gateway_alone_until_save() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = crate::Mercury::new();
            let root = app.library.as_ref().unwrap().root().to_owned();
            let origin = "http://127.0.0.1:1";
            crate::connections::save_test_token(&root, origin, "fixture-token").unwrap();
            app.connections.config.mode = crate::connections::Mode::Remote;
            app.connections.config.url = origin.into();
            app.refresh_gateway_route();
            app.config = go_config("kimi-k3");
            app.config.kind = ProviderKind::CommandCode;
            app.config.base_url = mercury_engine::COMMANDCODE.into();
            let directory = tempfile::tempdir().unwrap();
            let vault = EndpointStore::open(directory.path()).unwrap();
            let saved = vault.save(None, "Command Code", &app.config).unwrap();
            app.models.vault = Some(vault.clone());
            app.models.endpoints = vault.list().unwrap();
            app.models.selected_endpoint = Some(saved.id.clone());
            app.models.endpoint_name = "Command Code".into();
            app.screen = Screen::Provider;
            app.settings_view = settings::View::CustomEndpoints;
            let route = |vault: &EndpointStore| vault.list().unwrap().into_iter().find(|profile| profile.id == saved.id).map(|profile| saved_native_route(&profile)).unwrap();
            let before = route(&vault);
            let source = app.config.base_url.clone();
            let recommended = vec![route_model("kimi-k3", "responses", &[]), route_model("kimi-k4", "responses", &[])];

            // Test connection: the list arrives, and nothing is saved here or sent to the gateway.
            let _ = app.models_update(Action::Refresh);
            let request = app.catalog_request();
            let task = app.models_update(Action::Loaded(request, Ok((source.clone(), recommended.clone()))));
            assert!(iced_runtime::task::into_stream(task).is_none(), "a test sends the gateway nothing");
            assert_eq!(app.models.listed_models(&app.config), Some(2));
            assert_eq!(app.models.options.api_protocol, None);
            assert!(app.models.saved.entries.is_empty());
            assert_eq!(route(&vault), before);

            // Choose model: still nothing.
            let _ = app.models_update(Action::Open);
            let task = app.models_update(Action::Select("kimi-k4".into(), None));
            assert_eq!(app.config.model, "kimi-k4");
            assert_eq!(vault.config(&saved.id).unwrap().model, "kimi-k3");
            assert!(app.models.saved.entries.is_empty());
            drop(task);

            // Save stores the pick with the route its catalog entry recommends and sends the
            // gateway that provider. The list it then asks for saves the model's options.
            let task = app.models_update(Action::SaveEndpoint);
            assert!(app.models.error.is_none(), "{:?}", app.models.error);
            assert!(iced_runtime::task::into_stream(task).is_some(), "saving reaches the gateway");
            assert_eq!(vault.config(&saved.id).unwrap().model, "kimi-k4");
            assert_eq!(route(&vault).protocol.as_deref(), Some("responses"));
            let request = app.catalog_request();
            let _ = app.models_update(Action::Loaded(request, Ok((source, recommended))));
            assert_eq!(app.models.options.api_protocol.as_deref(), Some("responses"));
            assert_eq!(app.models.saved.entries.len(), 1);
        });
    }

    #[test]
    fn a_commandcode_preset_starts_with_zdr_on() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            let _ = app.update(Message::Models(Action::Preset(Preset::CommandCode)));
            assert_eq!(app.config.kind, ProviderKind::CommandCode);
            assert_eq!(app.config.base_url, mercury_engine::COMMANDCODE);
            assert!(app.models.options.zdr, "a new Command Code endpoint is ZDR-enabled");
        });
    }

    #[test]
    fn commandcode_payload_carries_route_and_zdr() {
        let config = Config {
            base_url: mercury_engine::COMMANDCODE.into(),
            model: "claude-sonnet-5-5".into(),
            api_key: "cc-fixture-key".into(),
            kind: ProviderKind::CommandCode,
            commandcode_env_zdr: None,
            cliproxyapi: None,
        };
        let options = GenerationOptions {
            api_protocol: Some("messages".into()),
            reasoning_efforts: vec!["low".into(), "high".into()],
            zdr: false,
            ..Default::default()
        };
        let body = remote_provider_payload(&config, &options);
        assert_eq!(body["kind"], "commandcode");
        assert_eq!(body["protocol"], "messages");
        assert_eq!(body["reasoning_efforts"], serde_json::json!(["low", "high"]));
        assert_eq!(body["zdr"], false);
    }

    #[test]
    fn commandcode_provider_label_and_studio_note() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            app.models.selected_endpoint = None;
            app.config.kind = ProviderKind::CommandCode;
            app.config.base_url = mercury_engine::COMMANDCODE.into();
            assert_eq!(provider_label(&app), "Command Code");
            assert!(shows_commandcode_studio_note(ProviderKind::CommandCode));
            assert!(!shows_commandcode_studio_note(ProviderKind::OpenCodeGo));
            assert!(!shows_opencode_go_usage(ProviderKind::CommandCode), "Command Code hides Go meters");
        });
    }

    #[test]
    fn commandcode_catalog_keeps_rows_with_only_supported_endpoints() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            app.config.kind = ProviderKind::CommandCode;
            app.models.catalog = vec![
                Model { id: "claude-sonnet-5-5".into(), supported_endpoints: vec!["/messages".into()], ..Default::default() },
                Model { id: "gpt-6-luna".into(), supported_endpoints: vec!["/chat/completions".into(), "/responses".into()], ..Default::default() },
            ];
            let groups = catalog_groups(&app);
            let default = groups.iter().find(|(group, _)| group.is_none()).unwrap();
            assert_eq!(default.1.len(), 2, "no OpenCode `is_chat` filter drops Command Code rows");
        });
    }

    #[test]
    fn toggling_zdr_persists_it_to_the_saved_endpoint() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            let directory = tempfile::tempdir().unwrap();
            let vault = EndpointStore::open(directory.path()).unwrap();
            let config = Config {
                base_url: mercury_engine::COMMANDCODE.into(),
                model: "claude-sonnet-5-5".into(),
                api_key: "cc-fixture-key".into(),
                kind: ProviderKind::CommandCode,
                commandcode_env_zdr: None,
                cliproxyapi: None,
            };
            let saved = vault.save(None, "Command Code", &config).unwrap();
            app.config = config;
            app.models.vault = Some(vault.clone());
            app.models.selected_endpoint = Some(saved.id.clone());
            app.models.options.zdr = true;
            let _ = app.update(Message::Models(Action::ToggleZdr));
            assert!(!app.models.options.zdr);
            let route = vault.native_route(&saved.id).unwrap().unwrap();
            assert!(!route.zdr, "the toggle writes the saved endpoint's route");
        });
    }

    #[test]
    fn opening_a_saved_go_endpoint_restores_its_route() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            let directory = tempfile::tempdir().unwrap();
            let vault = EndpointStore::open(directory.path()).unwrap();
            let config = go_config("kimi-k3");
            let saved = vault.save(None, "Go", &config).unwrap();
            vault.set_route(&saved.id, Some(&mercury_engine::models::NativeRoute {
                protocol: Some("messages".into()),
                ..Default::default()
            })).unwrap();
            app.models.vault = Some(vault.clone());
            app.models.endpoints = vault.list().unwrap();
            app.models.catalog_scope = Some(scope_for(&config.base_url, config.kind).unwrap());
            app.models.options = GenerationOptions::default();
            app.models.usage = Some(Default::default());
            let _ = app.update(Message::Models(Action::UseEndpoint(saved.id.clone())));
            assert_eq!(app.models.options.api_protocol.as_deref(), Some("messages"));
        });
    }

    #[test]
    fn opening_a_non_go_endpoint_keeps_the_usage_meters() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            let directory = tempfile::tempdir().unwrap();
            let vault = EndpointStore::open(directory.path()).unwrap();
            let config = Config { kind: ProviderKind::Auto, base_url: "https://example.test/v1".into(), model: "fixture-model".into(), api_key: "fixture-key".into(), commandcode_env_zdr: None, cliproxyapi: None };
            let saved = vault.save(None, "Custom", &config).unwrap();
            app.models.vault = Some(vault.clone());
            app.models.endpoints = vault.list().unwrap();
            app.models.catalog_scope = Some(scope_for(&config.base_url, config.kind).unwrap());
            app.models.usage = Some(Default::default());
            app.models.usage_loading = false;
            let _ = app.update(Message::Models(Action::UseEndpoint(saved.id)));
            assert!(app.models.usage.is_some());
            assert!(!app.models.usage_loading);
        });
    }

    #[test]
    fn toggling_zdr_ignores_a_running_turn_and_non_commandcode_kinds() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            app.config = Config {
                base_url: mercury_engine::COMMANDCODE.into(),
                model: "claude-sonnet-5-5".into(),
                api_key: "cc-fixture-key".into(),
                kind: ProviderKind::CommandCode,
                commandcode_env_zdr: None,
                cliproxyapi: None,
            };
            app.models.options.zdr = true;

            // A running turn blocks the toggle so the in-flight request keeps its setting,
            // even though the provider is Command Code.
            app.running = true;
            let _ = app.update(Message::Models(Action::ToggleZdr));
            assert!(app.models.options.zdr, "the toggle is inert while a turn runs");

            // A non-Command-Code provider blocks it too, even when nothing is running.
            app.running = false;
            app.config.kind = ProviderKind::OpenCodeGo;
            let _ = app.update(Message::Models(Action::ToggleZdr));
            assert!(app.models.options.zdr, "only Command Code has a ZDR toggle");

            // A non-Command-Code provider while a turn runs still blocks it.
            app.running = true;
            let _ = app.update(Message::Models(Action::ToggleZdr));
            assert!(app.models.options.zdr, "both guards are required");
            app.running = false;

            app.config.kind = ProviderKind::CommandCode;
            let _ = app.update(Message::Models(Action::ToggleZdr));
            assert!(!app.models.options.zdr, "the toggle flips when both guards pass");
        });
    }

    #[test]
    fn saving_and_resetting_model_options_preserves_the_zdr_choice() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            app.config.kind = ProviderKind::CommandCode;
            app.config.base_url = mercury_engine::COMMANDCODE.into();
            app.config.model = "fixture".into();
            app.models.catalog = vec![Model {
                id: app.config.model.clone(),
                supported_parameters: vec!["temperature".into()],
                ..Default::default()
            }];
            let directory = tempfile::tempdir().unwrap();
            app.models.dir = Some(directory.path().to_owned());
            app.models.options_readable = true;
            app.models.options.zdr = false;
            app.models.temperature = "0.7".into();
            app.models.max_output = "4096".into();
            app.models.reasoning = "high".into();
            app.running = false;
            let _ = app.update(Message::Models(Action::SaveOptions));
            assert!(!app.models.options.zdr, "saving model options keeps the user's ZDR choice");
            assert_eq!(app.models.options.temperature, Some(0.7));
            let saved: SavedOptions = serde_json::from_slice(
                &std::fs::read(directory.path().join("model-options.json")).unwrap(),
            ).unwrap();
            let entry = saved.entries.iter().find(|entry| entry.model == app.config.model).unwrap();
            assert!(!entry.options.zdr, "the saved options keep the user's ZDR choice");

            let _ = app.update(Message::Models(Action::ResetOptions));
            assert!(!app.models.options.zdr, "a reset keeps the user's ZDR choice");
            assert!(app.models.temperature.is_empty());
            assert!(app.models.max_output.is_empty());
            assert!(app.models.reasoning.is_empty());
        });
    }

    #[test]
    fn selecting_a_model_saves_options_for_catalog_and_cliproxyapi_routes_only() {
        crate::interaction_tests::isolated_ui_test(|| {
            // A kind that is neither catalog-routed nor CliProxyApi must not persist options.
            let (mut app, _) = crate::Mercury::new();
            app.running = false;
            app.config = Config {
                kind: ProviderKind::Auto,
                base_url: "https://example.test/v1".into(),
                model: "old-model".into(),
                api_key: "fixture-key".into(),
                commandcode_env_zdr: None,
                cliproxyapi: None,
            };
            app.models.options_readable = true;
            app.models.options.temperature = Some(0.9);
            app.models.catalog = vec![Model { id: "plain".into(), ..Default::default() }];
            app.models.saved.entries.clear();
            let _ = app.update(Message::Models(Action::Select("plain".into(), None)));
            assert_eq!(app.config.model, "plain", "the selection still applies");
            assert!(!app.models.saved.entries.iter().any(|entry| entry.model == "plain"),
                "a non-catalog, non-CliProxyApi route keeps no saved options");

            // Command Code is catalog-routed, so the selection is persisted.
            app.config = Config {
                kind: ProviderKind::CommandCode,
                base_url: mercury_engine::COMMANDCODE.into(),
                model: "old-model".into(),
                api_key: "cc-fixture-key".into(),
                commandcode_env_zdr: None,
                cliproxyapi: None,
            };
            app.models.catalog = vec![Model { id: "claude-sonnet-5-5".into(), ..Default::default() }];
            app.models.saved.entries.clear();
            let _ = app.update(Message::Models(Action::Select("claude-sonnet-5-5".into(), None)));
            assert_eq!(app.config.model, "claude-sonnet-5-5");
            assert!(app.models.saved.entries.iter().any(|entry| entry.model == "claude-sonnet-5-5"),
                "a catalog-routed selection saves its options");

            // CliProxyApi is persisted by its own endpoint-scoped branch.
            let (mut app, _) = crate::Mercury::new();
            app.running = false;
            app.config = Config {
                kind: ProviderKind::CliProxyApi,
                base_url: mercury_engine::CLIPROXYAPI.into(),
                model: "old-model".into(),
                api_key: "cpa-fixture-key".into(),
                commandcode_env_zdr: None,
                cliproxyapi: None,
            };
            app.models.options_readable = true;
            app.models.catalog = vec![Model { id: "cpa-model".into(), ..Default::default() }];
            app.models.saved.entries.clear();
            let _ = app.update(Message::Models(Action::Select("cpa-model".into(), None)));
            assert_eq!(app.config.model, "cpa-model");
            assert!(app.models.saved.entries.iter().any(|entry| entry.model == "cpa-model"),
                "a CliProxyApi selection saves its options");
        });
    }

    #[test]
    fn resetting_model_defaults_keeps_the_native_route() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            app.config = go_config("kimi-k3");
            app.models.options = GenerationOptions {
                provider_group: Some("team".into()),
                api_protocol: Some("responses".into()),
                api_base_url: Some("https://opencode.ai/inference/go/openai/v1".into()),
                reasoning_field: Some("reasoning_content".into()),
                reasoning_efforts: vec!["low".into()],
                ..Default::default()
            };
            let _ = app.update(Message::Models(Action::ResetOptions));
            assert_eq!(app.models.options.provider_group.as_deref(), Some("team"));
            assert_eq!(app.models.options.api_protocol.as_deref(), Some("responses"));
            assert_eq!(app.models.options.api_base_url.as_deref(), Some("https://opencode.ai/inference/go/openai/v1"));
            assert_eq!(app.models.options.reasoning_field.as_deref(), Some("reasoning_content"));
            assert_eq!(app.models.options.reasoning_efforts, ["low"]);
        });
    }

    #[test]
    fn usage_follows_only_the_current_account_and_latest_refresh() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            app.config = go_config("kimi-k3");
            let old = app.begin_usage();
            let new = app.begin_usage();
            app.usage_loaded(old.clone(), Err("old failure".into()));
            assert!(app.models.usage_loading);
            let quota = serde_json::from_value(serde_json::json!({
                "weekly":{"status":"rate-limited","percent":100}
            })).unwrap();
            app.usage_loaded(new.clone(), Ok(quota));
            app.usage_loaded(old, Ok(Default::default()));
            app.models.invalidate();
            assert_eq!(app.usage_display(), (true, false, true));
            assert!(app.models.usage.as_ref().unwrap().weekly.as_ref().unwrap().limited());
            app.config.api_key = "rotated".into();
            assert!(!new.matches(&app));
            app.usage_loaded(new, Err("old account".into()));
            assert!(app.models.usage_error.is_none());
            let latest = app.begin_usage();
            app.usage_loaded(latest, Err("unavailable".into()));
            assert!(app.models.usage.is_none());
            assert_eq!(app.models.usage_error.as_deref(), Some("unavailable"));
            let request = app.begin_usage();
            app.models.invalidate();
            app.usage_loaded(request, Ok(Default::default()));
            assert!(app.models.usage.is_none() && !app.models.usage_loading);
        });
    }

    #[test]
    fn usage_waits_for_a_successful_current_provider_change() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            app.config = go_config("kimi-k3");
            let first = app.begin_usage();
            app.models.selected_endpoint = Some("second".into());
            let second = app.begin_usage();
            app.models.usage_apply = Some(second.clone());
            assert_eq!(app.models_update(Action::UsageApplied(first, Ok(serde_json::json!({})))).units(), 0);
            assert!(app.current_usage(&second) && app.models.usage_loading);
            let _ = app.models_update(Action::UsageApplied(second, Err("not applied".into())));
            assert!(!app.models.usage_loading);
            assert!(app.models.usage.is_none());
            assert_eq!(app.models.error.as_deref(), Some("not applied"));
            let current = app.begin_usage();
            app.models.usage_apply = Some(current.clone());
            let task = app.models_update(Action::UsageApplied(current.clone(), Ok(serde_json::json!({}))));
            assert!(task.units() > 0 && app.models.usage_loading);
            assert!(!app.current_usage(&current));
        });
    }

    #[test]
    fn usage_retires_completed_requests_when_the_gateway_is_temporarily_inactive() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            app.config = go_config("kimi-k3");
            app.connections.config.mode = crate::connections::Mode::Remote;
            let pending = app.begin_usage();
            app.models.usage_apply = Some(pending.clone());
            app.connections.config.mode = crate::connections::Mode::Local;
            assert_eq!(app.usage_applied(pending, Ok(serde_json::json!({}))).units(), 0);
            app.connections.config.mode = crate::connections::Mode::Remote;
            assert_eq!(app.usage_display(), (true, false, true));
            let read = app.begin_usage();
            app.connections.config.mode = crate::connections::Mode::Local;
            app.usage_loaded(read, Ok(Default::default()));
            app.connections.config.mode = crate::connections::Mode::Remote;
            assert!(app.models.usage.is_none());
            assert_eq!(app.usage_display(), (true, false, true));
        });
    }

    #[test]
    fn usage_cannot_race_a_cold_remote_selection_or_failed_save() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            let origin = "http://127.0.0.1:1";
            crate::connections::save_test_token(app.library.as_ref().unwrap().root(), origin, "fixture-token").unwrap();
            app.connections.config.mode = crate::connections::Mode::Remote;
            app.connections.config.url = origin.into();
            app.refresh_gateway_route();
            let directory = tempfile::tempdir().unwrap();
            let vault = EndpointStore::open(directory.path()).unwrap();
            let saved = vault.save(None, "Go", &go_config("kimi-k3")).unwrap();
            app.models.vault = Some(vault);
            for action in [Action::UseEndpoint(saved.id), Action::SaveEndpoint] {
                let push = app.models_update(action);
                assert!(push.units() > 0);
                let pending = app.models.usage_apply.clone().unwrap();
                assert_eq!(app.refresh_opencode_usage().units(), 0);
                assert!(app.current_usage(&pending));
                assert_eq!(app.usage_display(), (true, true, false));
                let _ = app.usage_applied(pending, Err("busy".into()));
                assert_eq!(app.models_update(Action::RefreshUsage).units(), 0);
                assert_eq!(app.usage_display(), (true, false, false));
                assert_eq!(app.usage_error(true), Some("busy"));
                assert!(app.models.usage.is_none());
                app.connections.config.mode = crate::connections::Mode::Local;
                let other = app.begin_usage();
                app.usage_loaded(other, Ok(Default::default()));
                app.connections.config.mode = crate::connections::Mode::Remote;
                assert_eq!(app.usage_display(), (false, false, false));
                assert!(app.usage_error(false).is_some());
            }
        });
    }

    #[test]
    fn refreshing_usage_honors_go_and_the_running_guard() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            app.config = go_config("kimi-k3");
            app.running = false;
            app.models.usage_loading = false;
            let _ = app.update(Message::Models(Action::RefreshUsage));
            assert!(app.models.usage_loading);

            app.config = Config { kind: ProviderKind::Auto, base_url: "https://example.test/v1".into(), model: "m".into(), api_key: "k".into(), commandcode_env_zdr: None, cliproxyapi: None };
            app.models.usage = Some(Default::default());
            app.models.usage_loading = false;
            let _ = app.update(Message::Models(Action::RefreshUsage));
            assert!(!app.models.usage_loading);
            assert!(app.models.usage.is_none());

            app.config = go_config("kimi-k3");
            app.running = true;
            app.models.usage_loading = false;
            let _ = app.update(Message::Models(Action::RefreshUsage));
            assert!(!app.models.usage_loading);

            let request = app.begin_usage();
            let _ = app.update(Message::Models(Action::UsageLoaded(request, Ok(Default::default()))));
            assert!(!app.models.usage_loading);
            assert!(app.models.usage.is_some());
        });
    }

    #[test]
    fn saving_a_go_provider_records_its_route() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            app.config = go_config("kimi-k3");
            app.models.options = GenerationOptions {
                api_protocol: Some("responses".into()),
                api_base_url: Some("https://opencode.ai/inference/go/openai/v1".into()),
                ..Default::default()
            };
            app.models.endpoint_name = "OpenCode Go".into();
            app.models.selected_endpoint = None;
            let directory = tempfile::tempdir().unwrap();
            let vault = EndpointStore::open(directory.path()).unwrap();
            app.models.vault = Some(vault);
            app.persist_provider(false).unwrap();
            let id = app.models.selected_endpoint.clone().unwrap();
            let route = app.models.vault.as_ref().unwrap().native_route(&id).unwrap().unwrap();
            assert_eq!(route.protocol.as_deref(), Some("responses"));
            assert_eq!(route.base_url.as_deref(), Some("https://opencode.ai/inference/go/openai/v1"));
        });
    }

    #[test]
    fn provider_push_requires_a_changed_route_and_an_endpoint() {
        assert!(should_push_provider_route(true, true));
        assert!(!should_push_provider_route(false, true));
        assert!(!should_push_provider_route(true, false));
        assert!(!should_push_provider_route(false, false));
    }

    #[test]
    fn go_usage_refresh_requires_a_go_kind_and_a_catalog_scope() {
        assert!(should_refresh_go_usage(ProviderKind::OpenCodeGo, true));
        assert!(!should_refresh_go_usage(ProviderKind::OpenCodeGo, false));
        assert!(!should_refresh_go_usage(ProviderKind::Auto, true));
        assert!(!should_refresh_go_usage(ProviderKind::Auto, false));
    }


    /// The freshness windows are the whole on-open policy: a list younger than the window is not
    /// asked again, and a failed attempt holds the next one back for its own window.
    #[test]
    fn catalog_freshness_and_backoff_have_fixed_windows() {
        let now = Instant::now();
        assert!(catalog_is_stale(None, now), "an unknown age is stale");
        assert!(!catalog_is_stale(Some(now), now));
        assert!(!catalog_is_stale(Some(now - CATALOG_FRESH_FOR + Duration::from_secs(1)), now));
        assert!(catalog_is_stale(Some(now - CATALOG_FRESH_FOR), now));
        assert!(!catalog_backoff_active(None, now));
        assert!(!catalog_backoff_active(Some(now), now));
        assert!(catalog_backoff_active(Some(now + Duration::from_secs(1)), now));
    }

    /// A reply belongs to the profile, provider, endpoint and credential that asked for it.
    #[test]
    fn a_catalog_identity_separates_profile_endpoint_and_account() {
        let config = Config {
            kind: ProviderKind::Auto,
            base_url: "https://example.test/v1".into(),
            model: "shared".into(),
            api_key: "first".into(),
            ..Default::default()
        };
        let owner = catalog_key(Some(Path::new("one")), None, &config);
        assert_eq!(owner, catalog_key(Some(Path::new("one")), None, &config));
        assert_ne!(owner, catalog_key(Some(Path::new("two")), None, &config));
        assert_ne!(owner, catalog_key(None, None, &config));
        assert_ne!(owner, catalog_key(Some(Path::new("one")), Some("saved-endpoint"), &config));
        assert_ne!(owner, catalog_key(Some(Path::new("one")), None, &Config {
            api_key: "second".into(),
            ..config.clone()
        }));
        assert_ne!(owner, catalog_key(Some(Path::new("one")), None, &Config {
            base_url: "https://other.test/v1".into(),
            ..config.clone()
        }));
    }

    fn plain_config() -> Config {
        Config {
            kind: ProviderKind::Auto,
            base_url: "https://example.test/v1".into(),
            model: "chosen".into(),
            api_key: "fixture-key".into(),
            commandcode_env_zdr: None,
            cliproxyapi: None,
        }
    }

    fn plain_catalog() -> Vec<Model> {
        vec![Model { id: "chosen".into(), ..Default::default() }]
    }

    /// A reopened picker draws the list it already has and asks the owner once for a newer one,
    /// keeping the model, the search and the focus where the person left them.
    #[test]
    fn reopening_a_picker_shows_its_cached_list_and_revalidates_a_stale_one_once() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            app.config = plain_config();
            app.models.catalog = plain_catalog();
            app.models.catalog_at = Some(Instant::now());
            let generation = app.models.generation;

            let _ = app.update(Message::Models(Action::Open));
            assert!(app.models.picker);
            assert!(!app.models.loading, "a fresh list is not asked again");
            assert_eq!(app.models.generation, generation);

            let _ = app.update(Message::Models(Action::Close));
            app.models.catalog_at = Some(Instant::now() - CATALOG_FRESH_FOR);
            let _ = app.update(Message::Models(Action::Open));
            assert!(app.models.loading, "a stale list is revalidated on open");
            assert_eq!(app.models.generation, generation + 1, "exactly one request");
            assert_eq!(app.models.catalog.iter().map(|model| model.id.as_str()).collect::<Vec<_>>(), ["chosen"],
                "the cached rows are still shown");
            assert!(app.chat.route_key().is_none(), "opening the picker never dials a gateway");
            assert!(app.chat.tasks.is_empty(), "and never starts a machine to answer");

            let _ = app.update(Message::Models(Action::Open));
            assert_eq!(app.models.generation, generation + 1, "no second request while one is in flight");
        });
    }

    /// The reply to that revalidation lands in place: the current model, the typed search and the
    /// keyboard focus survive it.
    #[test]
    fn a_background_refresh_keeps_the_current_model_the_search_and_the_focus() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            app.config = plain_config();
            app.models.catalog = plain_catalog();
            app.models.catalog_at = None;
            let _ = app.update(Message::Models(Action::Open));
            assert!(app.models.loading);
            let _ = app.update(Message::Models(Action::Query("cho".into())));
            assert_eq!(app.models.query, "cho", "typing filters the rows the picker already shows");
            let return_focus = app.models.return_focus;

            let source = scope_for(&app.config.base_url, app.config.kind).unwrap();
            let request = app.catalog_request();
            let _ = app.update(Message::Models(Action::Loaded(
                request,
                Ok((source, vec![
                    Model { id: "chosen".into(), ..Default::default() },
                    Model { id: "newer".into(), ..Default::default() },
                ])),
            )));
            assert_eq!(app.config.model, "chosen", "the current model is not replaced by the refresh");
            assert_eq!(app.models.query, "cho", "the search the person typed is kept");
            assert!(app.models.picker, "the picker stays open");
            assert!(!app.models.loading);
            assert_eq!(app.models.catalog.len(), 2);
            assert_eq!(app.models.return_focus, return_focus, "the dismissal focus is not re-targeted");
            assert!(app.models.error.is_none());
        });
    }

    /// Notifications that arrive while a picker is open revalidate it once: the request already in
    /// flight absorbs them and at most one trailing request follows.
    #[test]
    fn catalog_notifications_while_the_picker_is_open_coalesce_into_one_more_refresh() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            app.config = plain_config();
            app.models.catalog = plain_catalog();
            app.models.catalog_at = Some(Instant::now());
            let _ = app.update(Message::Models(Action::Open));
            let generation = app.models.generation;

            for _ in 0..3 {
                let _ = app.update(Message::Models(Action::CatalogChanged("local".into())));
            }
            assert_eq!(app.models.generation, generation + 1, "three notifications, one request");
            assert!(app.models.loading);
            assert!(app.models.catalog_pending, "the two late ones wait for the reply");

            let source = scope_for(&app.config.base_url, app.config.kind).unwrap();
            let request = app.catalog_request();
            let _ = app.update(Message::Models(Action::Loaded(request, Ok((source.clone(), plain_catalog())))));
            assert_eq!(app.models.generation, generation + 2, "one trailing refresh covers them");
            assert!(!app.models.catalog_pending);
            assert!(app.models.catalog_at.is_some(), "the list that just landed is fresh");

            let request = app.catalog_request();
            let _ = app.update(Message::Models(Action::Loaded(request, Ok((source, plain_catalog())))));
            assert!(!app.models.loading);
            assert_eq!(app.models.generation, generation + 2, "and it coalesced into no third request");
        });
    }

    /// A notification for a closed picker spends no request and another machine's notification is
    /// not this list's business.
    #[test]
    fn catalog_notifications_wait_for_the_next_open_and_ignore_other_routes() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            app.config = plain_config();
            app.models.catalog = plain_catalog();
            app.models.catalog_at = Some(Instant::now());
            let generation = app.models.generation;

            let _ = app.update(Message::Models(Action::CatalogChanged("local".into())));
            assert_eq!(app.models.generation, generation, "a closed picker asks nothing now");
            assert!(app.models.catalog_at.is_none(), "but its cached list is known stale");
            let _ = app.update(Message::Models(Action::Open));
            assert_eq!(app.models.generation, generation + 1, "the next open revalidates it once");

            let source = scope_for(&app.config.base_url, app.config.kind).unwrap();
            let request = app.catalog_request();
            let _ = app.update(Message::Models(Action::Loaded(request, Ok((source, plain_catalog())))));
            let generation = app.models.generation;
            let _ = app.update(Message::Models(Action::CatalogChanged("elsewhere:9:other".into())));
            assert_eq!(app.models.generation, generation, "another route's catalog is not this list");
            assert!(app.models.catalog_at.is_some(), "and it does not mark this list stale");
        });
    }

    /// A failed refresh keeps the rows on screen and holds the next attempt back; the explicit
    /// Refresh control still asks at once.
    #[test]
    fn a_failed_refresh_keeps_the_cached_rows_and_waits_before_the_next_attempt() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            app.config = plain_config();
            app.models.catalog = plain_catalog();
            app.models.catalog_at = None;
            let _ = app.update(Message::Models(Action::Open));
            let request = app.catalog_request();
            let _ = app.update(Message::Models(Action::Loaded(request, Err("Catalog is offline".into()))));
            assert_eq!(app.models.catalog.iter().map(|model| model.id.as_str()).collect::<Vec<_>>(), ["chosen"],
                "the cached rows are untouched");
            assert_eq!(app.models.error.as_deref(), Some("Catalog is offline"));
            assert!(!app.models.loading);
            assert!(app.models.catalog_retry_at.is_some(), "the failed attempt armed its backoff");

            let _ = app.update(Message::Models(Action::Close));
            let generation = app.models.generation;
            let _ = app.update(Message::Models(Action::Open));
            assert_eq!(app.models.generation, generation, "an offline owner is not dialled once per open");
            assert!(!app.models.loading);

            let _ = app.update(Message::Models(Action::Refresh));
            assert_eq!(app.models.generation, generation + 1, "the Refresh control asks now");
            assert!(app.models.catalog_retry_at.is_none());
        });
    }

    /// A reply this picker did not ask for - another account, endpoint, profile or an older
    /// generation - never replaces the list or the loading state of the request in flight.
    #[test]
    fn a_late_reply_from_another_owner_is_dropped() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            app.config = plain_config();
            app.models.catalog = plain_catalog();
            app.models.catalog_at = None;
            let _ = app.update(Message::Models(Action::Open));
            let source = scope_for(&app.config.base_url, app.config.kind).unwrap();
            let current = app.catalog_request();
            let other = Model { id: "theirs".into(), ..Default::default() };

            for request in [
                CatalogRequest { owner: current.owner ^ 1, ..current.clone() },
                CatalogRequest { generation: current.generation.wrapping_sub(1), ..current.clone() },
                CatalogRequest { scope: "https://other.test/v1".into(), ..current.clone() },
            ] {
                let _ = app.update(Message::Models(Action::Loaded(request, Ok((source.clone(), vec![other.clone()])))));
                assert!(app.models.loading, "the request in flight still owns the state");
                assert_eq!(app.models.catalog.iter().map(|model| model.id.as_str()).collect::<Vec<_>>(), ["chosen"],
                    "a late reply never replaces this list");
            }

            let _ = app.update(Message::Models(Action::Loaded(current, Ok((source, vec![other.clone()])))));
            assert!(!app.models.loading);
            assert_eq!(app.models.catalog.iter().map(|model| model.id.as_str()).collect::<Vec<_>>(), ["theirs"],
                "the answer to the request in flight lands");
        });
    }

    /// Enter on the model that is already chosen closes the picker and changes nothing else.
    #[test]
    fn choosing_the_selected_model_again_only_closes_the_picker() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            // A catalog-routed provider saves its options on a pick, so a re-persist of an
            // unchanged pick would leave an entry behind.
            app.config = go_config("kimi-k3");
            app.models.catalog = vec![route_model("kimi-k3", "responses", &[])];
            app.models.catalog_at = Some(Instant::now());
            app.models.options.provider_group = None;
            let _ = app.update(Message::Models(Action::Open));
            assert!(app.models.picker);
            app.models.return_focus = None;

            let _ = app.update(Message::Models(Action::Select("kimi-k3".into(), None)));
            assert!(!app.models.picker, "the unchanged selection closes the picker");
            assert_eq!(app.config.model, "kimi-k3");
            assert_eq!(app.models.options.api_protocol.as_deref(), Some("responses"),
                "the row keeps the route its catalog entry names");
            assert!(app.models.saved.entries.is_empty(), "and nothing is re-persisted");
            assert!(app.models.error.is_none(), "a close is never a storage error");
        });
    }

    /// The owner a reply belongs to follows the account, the saved endpoint and the provider, so a
    /// reply for any of those is not this picker's answer.
    #[test]
    fn the_catalog_owner_follows_the_account_endpoint_and_provider() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _) = crate::Mercury::new();
            app.config = plain_config();
            let owner = app.catalog_owner();

            app.config.api_key = "another-account".into();
            let account = app.catalog_owner();
            assert_ne!(owner, account, "another account is another owner");

            app.config.api_key = "fixture-key".into();
            app.models.selected_endpoint = Some("saved-endpoint".into());
            let endpoint = app.catalog_owner();
            assert_ne!(owner, endpoint, "a saved endpoint is another owner");

            app.models.selected_endpoint = None;
            app.config.base_url = "https://other.test/v1".into();
            let provider = app.catalog_owner();
            assert_ne!(owner, provider, "another endpoint is another owner");

            app.config.kind = ProviderKind::OpenCodeGo;
            assert_ne!(provider, app.catalog_owner(), "another provider kind is another owner");

            app.config = plain_config();
            assert_eq!(owner, app.catalog_owner(), "the same owner reads the same key twice");
        });
    }

    /// A remote picker refreshes the list the gateway holds; when the recommendation it returns
    /// is the route the gateway already has, nothing is pushed and the picker settles. A
    /// recommendation that moves the route is still pushed.
    #[test]
    fn an_unchanged_remote_catalog_refresh_settles_and_a_changed_route_still_propagates() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = crate::Mercury::new();
            let root = app.library.as_ref().unwrap().root().to_owned();
            let origin = "http://127.0.0.1:1";
            crate::connections::save_test_token(&root, origin, "fixture-token").unwrap();
            app.connections.config.mode = crate::connections::Mode::Remote;
            app.connections.config.url = origin.into();
            app.refresh_gateway_route();
            // Command Code uses a catalog route like OpenCode Go without the usage call that
            // would reach the internet from a unit test.
            app.config = go_config("kimi-k3");
            app.config.kind = ProviderKind::CommandCode;
            app.config.base_url = mercury_engine::COMMANDCODE.into();

            // A saved endpoint shares its route with the gateway, so the picker pushes only when
            // its recommendation actually moves.
            let directory = tempfile::tempdir().unwrap();
            let vault = EndpointStore::open(directory.path()).unwrap();
            let saved = vault.save(None, "Command Code", &app.config).unwrap();
            app.models.vault = Some(vault);
            app.models.selected_endpoint = Some(saved.id.clone());

            let source = app.config.base_url.clone();
            let recommended = vec![route_model("kimi-k3", "responses", &[])];
            // The picker's own task is what carries `provider.set`: nothing to push means no
            // task at all, which is how the picker settles after an unchanged refresh.
            let _ = app.discover_models();
            let request = app.catalog_request();
            let task = app.models_update(Action::Loaded(
                request,
                Ok((source.clone(), recommended.clone())),
            ));
            assert!(
                iced_runtime::task::into_stream(task).is_some(),
                "the first load pushes the route the gateway does not hold yet"
            );
            assert_eq!(app.models.options.api_protocol.as_deref(), Some("responses"));
            let first_route = app.models.options.native_route();

            // The same recommendation again: nothing changes, so no push task is queued.
            let _ = app.discover_models();
            let request = app.catalog_request();
            let task = app.models_update(Action::Loaded(
                request,
                Ok((source.clone(), recommended)),
            ));
            assert_eq!(app.models.options.native_route(), first_route);
            assert!(
                iced_runtime::task::into_stream(task).is_none(),
                "an unchanged recommendation settles instead of pushing again"
            );

            // A notification from another gateway client refreshes the rows. The desktop's
            // saved endpoint cannot replace the provider that client just selected.
            app.models.picker = true;
            let notice = app.chat.route_event_key();
            let _ = app.models_update(Action::CatalogChanged(notice));
            assert!(app.models.loading);
            let request = app.catalog_request();
            let moved = vec![route_model("kimi-k3", "messages", &[])];
            let task = app.models_update(Action::Loaded(request, Ok((source.clone(), moved))));
            assert!(iced_runtime::task::into_stream(task).is_none());
            assert_eq!(app.models.options.native_route(), first_route);
            assert_eq!(app.models.catalog[0].recommended_api.as_deref(), Some("messages"));

            // Finishing an explicit refresh after switching machines cannot write to the new
            // machine either, even when both pickers use the same local endpoint.
            let _ = app.discover_models();
            let request = app.catalog_request();
            let second = "http://127.0.0.1:2";
            crate::connections::save_test_token(&root, second, "fixture-token").unwrap();
            app.connections.config.url = second.into();
            let moved = vec![route_model("kimi-k3", "messages", &[])];
            let task = app.models_update(Action::Loaded(request, Ok((source.clone(), moved))));
            assert!(iced_runtime::task::into_stream(task).is_none());
            assert_eq!(app.models.options.native_route(), first_route);
            app.connections.config.url = origin.into();

            // Explicit discovery still applies and propagates a changed recommendation.
            let moved = vec![route_model("kimi-k3", "messages", &[])];
            let _ = app.discover_models();
            let request = app.catalog_request();
            let task = app.models_update(Action::Loaded(request, Ok((source, moved))));
            assert!(
                iced_runtime::task::into_stream(task).is_some(),
                "a changed recommendation is still pushed"
            );
            assert_eq!(app.models.options.api_protocol.as_deref(), Some("messages"));
        });
    }

}
