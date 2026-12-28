//! Profile-owned fallback routes for the active chat turn.

use crate::{
    Config, ProviderKind,
    cliproxyapi::{ImportedSelection, Wire, root, valid_group, validate_url},
    inference::{InferenceTarget, ProviderRoute},
    models::{GenerationOptions, Model, cached_catalog},
    provider::{Protocol, Provider, retry_until},
};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::Path,
    sync::{Arc, LazyLock, Mutex},
    time::Instant,
};

mod pool;
pub use pool::CredentialPool;
pub(crate) use pool::Member;

static COOLDOWNS: LazyLock<Mutex<HashMap<[u8; 32], Instant>>> = LazyLock::new(Default::default);

pub(crate) fn cooldown_until(identity: &[u8; 32]) -> Option<Instant> {
    COOLDOWNS
        .lock()
        .expect("provider cooldowns")
        .get(identity)
        .copied()
        .filter(|deadline| *deadline > Instant::now())
}

pub(crate) fn cooling(identity: &[u8; 32]) -> bool {
    cooldown_until(identity).is_some()
}

pub(crate) fn note_failure(provider: &Provider, error: &anyhow::Error) {
    let Some(until) = retry_until(error) else {
        return;
    };
    let now = Instant::now();
    if until <= now {
        return;
    }
    let mut entries = COOLDOWNS.lock().expect("provider cooldowns");
    entries.retain(|_, deadline| *deadline > now);
    let identity = crate::provider::failed_cooldown_identity(error).unwrap_or_else(|| provider.cooldown_identity());
    let entry = entries.entry(identity).or_insert(until);
    *entry = (*entry).max(until);
    if entries.len() > 64
        && let Some(oldest) = entries
            .iter()
            .min_by_key(|(_, until)| *until)
            .map(|(key, _)| *key)
    {
        entries.remove(&oldest);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProtocolFamily {
    ChatCompletions,
    Responses,
    AnthropicMessages,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthFamily {
    ApiKey,
    ManagedOAuth,
    Local,
    PluginProxy,
}

/// Classification of one resolved inference route by wire protocol, auth family,
/// and advertised model capabilities.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteClassification {
    pub protocol: ProtocolFamily,
    pub auth_family: AuthFamily,
    pub streaming: bool,
    pub tools: Option<bool>,
    pub reasoning: Option<bool>,
    pub images: Option<bool>,
    pub pdf: Option<bool>,
    pub audio: Option<bool>,
    pub structured_output: Option<bool>,
    pub context_window: Option<u64>,
}

/// Capabilities required by a turn or auxiliary call before a fallback route is eligible.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RequiredCapabilities {
    pub tools: bool,
    pub images: bool,
    pub pdf: bool,
    /// The request carries an attached audio clip.
    pub audio: bool,
    pub reasoning: bool,
    pub structured_output: bool,
}

impl RequiredCapabilities {
    /// Rejects a cataloged model only when it explicitly advertises `Some(false)` for a
    /// required capability. Audio and PDF input require a positive catalog entry.
    pub fn check_model(&self, model: &Model) -> Result<(), &'static str> {
        if self.tools && model.supports_tools == Some(false) {
            return Err("model does not advertise tool calling");
        }
        if self.images && model.supports_vision == Some(false) {
            return Err("model does not advertise image input");
        }
        if self.pdf && model.supports_pdf != Some(true) {
            return Err("model does not advertise PDF input");
        }
        if self.audio && model.supports_audio != Some(true) {
            return Err("model does not advertise audio input");
        }
        if self.reasoning && model.supports_reasoning == Some(false) {
            return Err("model does not advertise reasoning");
        }
        if self.structured_output && model.supports_structured_output == Some(false) {
            return Err("model does not advertise structured JSON output");
        }
        Ok(())
    }

    /// Checks a fallback against its catalog entry. A route whose catalog does not list the model
    /// stays eligible for requests without audio or PDF input.
    fn check_route(&self, model: Option<&Model>) -> Result<(), &'static str> {
        match model {
            Some(model) => self.check_model(model),
            None if self.pdf => Err("model does not advertise PDF input"),
            None if self.audio => Err("model does not advertise audio input"),
            None => Ok(()),
        }
    }
}

/// Whether the request carries a clip this profile sends as audio, so a fallback has to accept it.
pub(crate) fn sends_audio(provider: &Provider, messages: &[serde_json::Value]) -> bool {
    provider.options().audio_input != crate::settings::AudioInput::Text && messages.iter().any(crate::attachment::has_audio)
}

pub(crate) fn classify_route(provider: &Provider) -> RouteClassification {
    let protocol = match provider.protocol_kind() {
        Protocol::OpenAi => ProtocolFamily::ChatCompletions,
        Protocol::Responses => ProtocolFamily::Responses,
        Protocol::Anthropic => ProtocolFamily::AnthropicMessages,
    };
    let config = provider.config();
    let auth_family = if config.kind == ProviderKind::CliProxyApi {
        AuthFamily::PluginProxy
    } else if crate::portal::is_portal(&config.base_url)
        || (config.api_key.is_empty() && crate::accounts::for_base_url(&config.base_url).is_some())
    {
        AuthFamily::ManagedOAuth
    } else if reqwest::Url::parse(&config.base_url)
        .ok()
        .is_some_and(|url| matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "::1")))
    {
        AuthFamily::Local
    } else {
        AuthFamily::ApiKey
    };
    let model = catalog_model(config, provider.options().provider_group.as_deref());
    RouteClassification {
        protocol,
        auth_family,
        streaming: true,
        tools: model.as_ref().and_then(|m| m.supports_tools),
        reasoning: model.as_ref().and_then(|m| m.supports_reasoning),
        images: model.as_ref().and_then(|m| m.supports_vision),
        pdf: model.as_ref().and_then(|m| m.supports_pdf),
        audio: model.as_ref().and_then(|m| m.supports_audio),
        structured_output: model.as_ref().and_then(|m| m.supports_structured_output),
        context_window: model.as_ref().and_then(|m| m.context_length),
    }
}

fn catalog_model(config: &Config, group: Option<&str>) -> Option<Model> {
    let wanted = config.model.trim();
    cached_catalog(config)?
        .into_iter()
        .find(|model| model.id == wanted)
        .map(|model| model.for_provider_group(group))
}

/// Mercury 1.0 `provider_routing` cost/privacy/allowlist preferences, applied both as
/// OpenRouter's `provider` object and as eligibility checks during profile fallback.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RoutingRule {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sort: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub only: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ignore: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub order: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub require_parameters: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_collection: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub free_only: Option<bool>,
}

impl RoutingRule {
    pub fn validate(&self) -> Result<()> {
        if let Some(sort) = &self.sort {
            ensure!(
                matches!(sort.as_str(), "price" | "throughput" | "latency"),
                "provider_routing.sort must be price, throughput, or latency"
            );
        }
        if let Some(dc) = &self.data_collection {
            ensure!(
                matches!(dc.as_str(), "allow" | "deny"),
                "provider_routing.data_collection must be allow or deny"
            );
        }
        for list in [&self.only, &self.ignore, &self.order] {
            ensure!(list.len() <= 32, "provider_routing list supports at most 32 entries");
            for slug in list {
                ensure!(
                    !slug.trim().is_empty() && slug.len() <= 128 && !slug.chars().any(char::is_control),
                    "Invalid provider_routing provider slug"
                );
            }
        }
        Ok(())
    }

    fn merged_with(&self, override_rule: &Self) -> Self {
        Self {
            sort: override_rule.sort.clone().or_else(|| self.sort.clone()),
            only: if override_rule.only.is_empty() { self.only.clone() } else { override_rule.only.clone() },
            ignore: if override_rule.ignore.is_empty() { self.ignore.clone() } else { override_rule.ignore.clone() },
            order: if override_rule.order.is_empty() { self.order.clone() } else { override_rule.order.clone() },
            require_parameters: override_rule.require_parameters.or(self.require_parameters),
            data_collection: override_rule.data_collection.clone().or_else(|| self.data_collection.clone()),
            free_only: override_rule.free_only.or(self.free_only),
        }
    }

    pub fn to_openrouter_json(&self) -> Option<Value> {
        let mut map = Map::new();
        if let Some(sort) = &self.sort { map.insert("sort".into(), Value::String(sort.clone())); }
        if !self.only.is_empty() { map.insert("only".into(), serde_json::json!(self.only)); }
        if !self.ignore.is_empty() { map.insert("ignore".into(), serde_json::json!(self.ignore)); }
        if !self.order.is_empty() { map.insert("order".into(), serde_json::json!(self.order)); }
        if let Some(req) = self.require_parameters { map.insert("require_parameters".into(), Value::Bool(req)); }
        if let Some(dc) = &self.data_collection { map.insert("data_collection".into(), Value::String(dc.clone())); }
        (!map.is_empty()).then_some(Value::Object(map))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProviderRoutingPolicy {
    #[serde(flatten)]
    pub defaults: RoutingRule,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub models: BTreeMap<String, RoutingRule>,
}

fn normalize_model_key(model: &str) -> String {
    let trimmed = model.trim().to_ascii_lowercase();
    let stripped = trimmed.strip_prefix("openrouter/").unwrap_or(&trimmed);
    stripped.replace('.', "-")
}

fn is_openrouter_url(base_url: &str) -> bool {
    reqwest::Url::parse(base_url)
        .ok()
        .is_some_and(|url| url.host_str() == Some("openrouter.ai"))
}

fn candidate_slugs(route: &FallbackProvider, config: &Config) -> Vec<String> {
    let mut slugs = vec![route.provider.to_ascii_lowercase()];
    if let Some(id) = route.provider.strip_prefix("account:").or_else(|| route.provider.strip_prefix("endpoint:")) {
        slugs.push(id.to_ascii_lowercase());
    }
    if let Some(group) = &route.provider_group {
        slugs.push(group.to_ascii_lowercase());
    }
    if let Ok(url) = reqwest::Url::parse(&config.base_url)
        && let Some(host) = url.host_str()
    {
        let host_lower = host.to_ascii_lowercase();
        slugs.push(host_lower.clone());
        for label in host_lower.split('.') {
            if !label.is_empty() && !matches!(label, "api" | "www" | "com" | "ai" | "io" | "dev" | "net" | "org") {
                slugs.push(label.to_owned());
            }
        }
    }
    slugs
}

impl ProviderRoutingPolicy {
    pub fn validate(&self) -> Result<()> {
        self.defaults.validate()?;
        ensure!(self.models.len() <= 64, "provider_routing.models supports at most 64 overrides");
        for (model, rule) in &self.models {
            ensure!(!model.trim().is_empty() && model.len() <= 256, "Invalid provider_routing model key");
            rule.validate()?;
        }
        Ok(())
    }

    pub fn effective_for_model(&self, model: &str) -> RoutingRule {
        let target = normalize_model_key(model);
        let found = self
            .models
            .get(model)
            .or_else(|| {
                self.models
                    .iter()
                    .find(|(key, _)| normalize_model_key(key) == target)
                    .map(|(_, rule)| rule)
            });
        match found {
            Some(override_rule) => self.defaults.merged_with(override_rule),
            None => self.defaults.clone(),
        }
    }

    pub fn openrouter_provider_json(&self, model: &str) -> Option<Value> {
        self.effective_for_model(model).to_openrouter_json()
    }

    pub fn check_candidate(
        &self,
        route: &FallbackProvider,
        config: &Config,
        model: Option<&Model>,
        effective_zdr: bool,
    ) -> Result<(), String> {
        let rule = self.check_candidate_access(route, config, effective_zdr)?;
        check_candidate_cost(&rule, config, model)
    }

    fn check_candidate_access(
        &self,
        route: &FallbackProvider,
        config: &Config,
        effective_zdr: bool,
    ) -> Result<RoutingRule, String> {
        let rule = self.effective_for_model(&config.model);
        let openrouter = is_openrouter_url(&config.base_url);
        if rule.data_collection.as_deref() == Some("deny")
            && config.kind.is_commandcode()
            && !effective_zdr
        {
            return Err("disables Zero Data Retention under data_collection=deny".into());
        }
        let slugs = candidate_slugs(route, config);
        // On OpenRouter routes, `only` filters upstream OpenRouter providers via `body["provider"]`,
        // so do not reject the OpenRouter route itself for lacking an upstream slug in its host name.
        if !openrouter
            && !rule.only.is_empty()
            && !rule.only.iter().any(|allowed| slugs.iter().any(|s| s == &allowed.to_ascii_lowercase()))
        {
            return Err("excluded by profile routing allowlist".into());
        }
        if rule.ignore.iter().any(|blocked| slugs.iter().any(|s| s == &blocked.to_ascii_lowercase())) {
            return Err("blocked by profile routing ignore list".into());
        }
        Ok(rule)
    }
}

fn check_candidate_cost(rule: &RoutingRule, config: &Config, model: Option<&Model>) -> Result<(), String> {
    let confirmed_free = model.is_some_and(|model| model.advertised_free)
        || (is_openrouter_url(&config.base_url) && config.model.trim().ends_with(":free"));
    if rule.free_only == Some(true) && !confirmed_free {
        return Err("excluded by free_only cost policy (route pricing is not confirmed free)".into());
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FallbackProvider {
    /// "chat", "endpoint:<saved id>", or "account:<managed account id>".
    pub provider: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_group: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_mode: Option<Wire>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
}

#[derive(Default)]
pub struct ImportedFallbacks {
    pub primary: Option<Vec<FallbackProvider>>,
    pub delegation: Option<Vec<FallbackProvider>>,
}

pub(crate) fn routes(
    profile: &Path, native: &crate::settings::ProfileSettings, delegated: bool,
) -> Vec<FallbackProvider> {
    if delegated && let Some(routes) = &native.delegation_fallback_providers {
        return routes.clone();
    }
    if !delegated && let Some(routes) = &native.fallback_providers {
        return routes.clone();
    }
    let imported = crate::models::cliproxyapi_fallbacks(profile);
    if delegated && let Some(routes) = imported.delegation {
        return routes;
    }
    native.fallback_providers.clone().or(imported.primary).unwrap_or_default()
}

/// Whether the primary turn can fall back to another configured provider.
pub fn has_primary_fallbacks(profile: &Path, settings: &crate::settings::ProfileSettings) -> bool {
    !routes(profile, settings, false).is_empty()
}

pub(crate) fn validate(routes: &[FallbackProvider]) -> Result<()> {
    ensure!(routes.len() <= 8, "Set up to eight provider fallbacks");
    let mut seen = HashSet::new();
    for route in routes {
        InferenceTarget::parse(&route.provider)?;
        ensure!(
            !route.model.trim().is_empty()
                && route.model.len() <= 256
                && !route.model.chars().any(char::is_control),
            "Enter a model ID for each fallback"
        );
        ensure!(
            route.provider_group.as_deref().is_none_or(valid_group),
            "Invalid fallback provider group"
        );
        if let Some(url) = &route.base_url {
            validate_url(url)?;
        }
        ensure!(seen.insert(route), "Remove duplicate provider fallbacks");
    }
    Ok(())
}

fn configure_selection(config: &mut Config, group: Option<String>, base_url: Option<String>) -> Result<()> {
    let mut settings = config.cliproxyapi.as_deref().cloned().unwrap_or_default();
    if let Some(profile) = &settings.imported
        && let Some(base) = &profile.source_base
    {
        config.base_url.clone_from(base);
    }
    if settings.billing.is_none() && let Some(base) = &base_url {
        config.base_url = root(base)?.to_string();
    }
    if let Some(base_url) = base_url {
        settings.imported.get_or_insert_with(Default::default).selected = Some(ImportedSelection {
            model: Some(config.model.clone()),
            group,
            wire: None,
            base_url: Some(base_url),
        });
    }
    config.cliproxyapi = Some(Arc::new(settings));
    Ok(())
}

fn fallback_options(
    base: &GenerationOptions,
    group: Option<String>,
    native: &crate::models::NativeRoute,
    proxy: bool,
) -> GenerationOptions {
    let mut options = GenerationOptions {
        provider_group: group,
        max_output_tokens: base.max_output_tokens,
        reasoning_effort: proxy
            .then(|| base.reasoning_effort.clone())
            .flatten(),
        session_id: base.session_id.clone(),
        cache_tier: base.cache_tier,
        audio_input: base.audio_input,
        ..Default::default()
    };
    if !proxy {
        options.fill_native_route(native);
    }
    options
}

pub(crate) struct Chain {
    primary: Config,
    options: GenerationOptions,
    remaining: std::vec::IntoIter<FallbackProvider>,
    pool_size: Option<usize>,
    routing: ProviderRoutingPolicy,
    required: RequiredCapabilities,
    skipped: Vec<String>,
}

impl Chain {
    pub(crate) fn new(
        primary: Config,
        options: GenerationOptions,
        routes: Vec<FallbackProvider>,
    ) -> Self {
        let routes = if primary.kind.is_plugin() { Vec::new() } else { routes };
        Self {
            primary,
            options,
            remaining: routes.into_iter(),
            pool_size: None,
            routing: ProviderRoutingPolicy::default(),
            required: RequiredCapabilities::default(),
            skipped: Vec::new(),
        }
    }

    pub(crate) fn with_policy(mut self, routing: ProviderRoutingPolicy) -> Self {
        self.routing = routing;
        self
    }

    pub(crate) fn with_required(mut self, required: RequiredCapabilities) -> Self {
        self.required = required;
        self
    }

    pub(crate) fn set_tools(&mut self, tools: bool) {
        self.required.tools = tools;
    }

    pub(crate) fn set_images(&mut self, images: bool) {
        self.required.images = images;
    }

    pub(crate) fn set_pdf(&mut self, pdf: bool) {
        self.required.pdf = pdf;
    }

    pub(crate) fn set_audio(&mut self, audio: bool) {
        self.required.audio = audio;
    }

    pub(crate) fn has_next(&self) -> bool {
        self.remaining.len() != 0
    }

    pub(crate) fn exhaustion_error(&self, primary: anyhow::Error) -> anyhow::Error {
        let skipped = self.skipped.join("; ");
        if self.pool_size.is_some() {
            // The turn history stores this error. A refusal can echo private
            // request details even when every member was tried.
            let status = crate::provider::error_status(&primary)
                .map(|code| format!(" after HTTP {code}"))
                .unwrap_or_default();
            let summary = format!("No eligible saved credential for this model and profile{status}");
            return if skipped.is_empty() {
                anyhow::Error::msg(summary)
            } else {
                anyhow::anyhow!("{summary} ({skipped})")
            };
        }
        if skipped.is_empty() {
            return primary;
        }
        anyhow::anyhow!("{primary:#}. No eligible fallback route remained ({skipped})")
    }

    /// Start the resolved primary route, walking this chain when its client cannot be
    /// built or its model route cannot be resolved. The chain is empty under an
    /// explicit route pin or a restricted delegation, so the primary's own error is
    /// then returned unchanged; a switch names the route that answers and keeps the
    /// primary's credentials out of the fallback's failure text.
    pub(crate) async fn start_primary(
        &mut self,
        profile: &Path,
        seen: &mut HashSet<[u8; 32]>,
        config: Config,
        options: GenerationOptions,
        delegate_wire: Option<Wire>,
        events: &async_channel::Sender<crate::Event>,
    ) -> Result<Provider> {
        let error = match Provider::new_with_options(config, options) {
            Ok(provider) => match provider.with_model_route().await {
                // Each fallback already chose its own protocol and credential renewal in next().
                Ok(provider) => return Ok(provider.override_wire(delegate_wire)?.renewing(&self.primary)),
                Err(error) => error,
            },
            Err(error) => error,
        };
        // Cancellation and a hosted-room policy refusal stay authoritative over the walk.
        crate::hosted_effects::check()?;
        let Some(next) = self.next(profile, seen).await else {
            return Err(self.exhaustion_error(error));
        };
        let _ = events.try_send(crate::Event::Warning(format!(
            "Could not start the primary provider. Using fallback model {} for this turn.",
            next.config().model
        )));
        Ok(next.protect_fallback(self.primary.credential_values().map(str::to_owned).collect()))
    }

    pub(crate) async fn after_cooldown(
        &mut self,
        primary: Provider,
        profile: &Path,
        tried: &mut HashSet<[u8; 32]>,
        events: &async_channel::Sender<crate::Event>,
    ) -> Provider {
        tried.insert(primary.route_identity());
        if self.has_next() && cooling(&primary.cooldown_identity())
            && let Some(next) = self.next(profile, tried).await
        {
            let _ = events.try_send(crate::Event::Warning(format!(
                "The primary provider is rate limited. Using fallback model {}.", next.config().model
            )));
            next.protect_fallback(primary.failed_credentials())
        } else {
            primary
        }
    }

    pub(crate) async fn next(
        &mut self,
        profile: &Path,
        seen: &mut HashSet<[u8; 32]>,
    ) -> Option<Provider> {
        if let Some(size) = self.pool_size {
            return self.next_member(profile, seen, size).await;
        }
        for route in self.remaining.by_ref() {
            let label = format!("{} ({})", route.model, route.provider);
            let Ok(target) = InferenceTarget::parse(&route.provider) else {
                self.skipped.push(format!("{label}: invalid target"));
                continue;
            };
            let chat = ProviderRoute::new(self.primary.clone(), self.options.provider_group.clone())
                .with_native(self.options.native_route())
                .with_session(self.options.session_id.clone());
            let Ok(resolved) = target.resolve(profile, Some(&chat), Some(&route.model)) else {
                self.skipped.push(format!("{label}: route is unavailable in this profile"));
                continue;
            };
            let (mut config, named_group, native) = (resolved.config, resolved.group, resolved.native);
            if config.kind.is_plugin() {
                self.skipped.push(format!("{label}: select this provider explicitly"));
                continue;
            }
            let proxy = config.kind == ProviderKind::CliProxyApi;
            if !proxy && (route.api_mode.is_some() || route.provider_group.is_some() || route.base_url.is_some()) {
                self.skipped.push(format!("{label}: proxy-only options on non-proxy route"));
                continue;
            }
            let group = route.provider_group.clone().or(named_group);
            if proxy && configure_selection(&mut config, group.clone(), route.base_url.clone()).is_err() {
                self.skipped.push(format!("{label}: proxy selection failed"));
                continue;
            }
            let effective_zdr = config.commandcode_env_zdr.unwrap_or(native.zdr);
            let rule = match self.routing.check_candidate_access(&route, &config, effective_zdr) {
                Ok(rule) => rule,
                Err(reason) => {
                    self.skipped.push(format!("{label}: {reason}"));
                    continue;
                }
            };
            let model_meta = if proxy {
                catalog_model(&config, group.as_deref())
            } else {
                tokio::time::timeout(std::time::Duration::from_secs(3), crate::models::discover(config.clone()))
                    .await.ok().and_then(Result::ok)
                    .and_then(|models| models.into_iter().find(|model| model.id == config.model))
            };
            if let Err(reason) = check_candidate_cost(&rule, &config, model_meta.as_ref()) {
                self.skipped.push(format!("{label}: {reason}"));
                continue;
            }
            if let Err(reason) = self.required.check_route(model_meta.as_ref()) {
                self.skipped.push(format!("{label}: {reason}"));
                continue;
            }
            let mut options = fallback_options(&self.options, group, &native, proxy);
            options.openrouter_provider = self.routing.openrouter_provider_json(&config.model);
            let Ok(resolved) = Provider::resolve_config(config.clone()).await else {
                self.skipped.push(format!("{label}: credentials unavailable or expired"));
                continue;
            };
            let Ok(provider) = Provider::new_with_options(resolved, options) else {
                self.skipped.push(format!("{label}: invalid provider options"));
                continue;
            };
            let Ok(provider) = provider.with_model_route().await else {
                self.skipped.push(format!("{label}: model route resolution failed"));
                continue;
            };
            let Ok(provider) = provider.override_wire(route.api_mode) else {
                self.skipped.push(format!("{label}: unsupported protocol override"));
                continue;
            };
            let provider = provider.renewing(&config);
            let identity = provider.route_identity();
            if cooling(&provider.cooldown_identity()) {
                self.skipped.push(format!("{label}: rate limited / cooling down"));
                continue;
            }
            if seen.insert(identity) {
                return Some(provider.with_fallback_pdf(model_meta.and_then(|model| model.supports_pdf)));
            }
        }
        None
    }
}

#[cfg(test)]
mod route_selection_tests {
    use super::*;
    use crate::cliproxyapi::{CliproxyApiOptions, ImportedProfile};

    #[test]
    fn model_routing_overrides_match_aliases_and_keep_unrelated_defaults() {
        let policy = ProviderRoutingPolicy {
            defaults: RoutingRule { sort: Some("price".into()), ..Default::default() },
            models: BTreeMap::from([(
                "openrouter/acme/model.4".into(),
                RoutingRule { sort: Some("throughput".into()), ..Default::default() },
            )]),
        };
        assert_eq!(policy.effective_for_model(" ACME/Model-4 ").sort.as_deref(), Some("throughput"));
        assert_eq!(policy.effective_for_model("acme/model-5").sort.as_deref(), Some("price"));
    }

    #[test]
    fn cooldown_lookup_returns_only_live_deadlines() {
        let live = [201; 32];
        let expired = [202; 32];
        let now = Instant::now();
        let deadline = now + std::time::Duration::from_secs(60);
        {
            let mut entries = COOLDOWNS.lock().unwrap();
            entries.insert(live, deadline);
            entries.insert(expired, now);
        }
        assert_eq!(cooldown_until(&live), Some(deadline));
        assert!(cooling(&live));
        assert_eq!(cooldown_until(&expired), None);
        assert!(!cooling(&expired));
        let mut entries = COOLDOWNS.lock().unwrap();
        entries.remove(&live);
        entries.remove(&expired);
    }

    #[test]
    fn primary_fallback_check_uses_the_effective_profile_list() {
        let profile = tempfile::tempdir().unwrap();
        let mut settings = crate::settings::ProfileSettings::default();
        assert!(!has_primary_fallbacks(profile.path(), &settings));
        settings.fallback_providers = Some(vec![FallbackProvider {
            provider: "chat".into(), model: "fallback".into(),
            provider_group: None, api_mode: None, base_url: None,
        }]);
        assert!(has_primary_fallbacks(profile.path(), &settings));
        settings.fallback_providers = Some(Vec::new());
        assert!(!has_primary_fallbacks(profile.path(), &settings));
    }

    #[test]
    fn a_fallback_needs_audio_only_when_the_request_will_send_a_clip() {
        use crate::settings::AudioInput::{Auto, Native, Text};
        use serde_json::json;

        let messages = [
            json!({"role": "user", "content": [{"type": "text", "text": "Listen"}]}),
            json!({"role": "user", "content": [{"type": "input_audio", "input_audio": {"format": "mp3", "data": "AAAA"}}]}),
        ];
        for (audio_input, expected) in [(Auto, true), (Native, true), (Text, false)] {
            let provider = Provider::new_with_options(
                Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), ..Default::default() },
                GenerationOptions { audio_input, ..Default::default() },
            ).unwrap();
            assert!(!sends_audio(&provider, &messages[..1]));
            assert_eq!(sends_audio(&provider, &messages), expected);
        }
    }

    #[test]
    fn fallback_options_keep_the_session_and_only_fill_native_routes_for_direct_providers() {
        let base = GenerationOptions {
            session_id: "ses_fallback".into(),
            cache_tier: crate::prompt_cache::Tier::OneHour,
            max_output_tokens: Some(321),
            reasoning_effort: Some("high".into()),
            audio_input: crate::settings::AudioInput::Text,
            ..Default::default()
        };
        let native = crate::models::NativeRoute {
            protocol: Some("responses".into()),
            base_url: Some("https://native.example/v1".into()),
            ..Default::default()
        };
        let proxy = fallback_options(&base, Some("team".into()), &native, true);
        assert_eq!(proxy.session_id, "ses_fallback");
        assert_eq!(proxy.cache_tier, crate::prompt_cache::Tier::OneHour);
        assert_eq!(proxy.provider_group.as_deref(), Some("team"));
        assert_eq!(proxy.max_output_tokens, Some(321));
        assert_eq!(proxy.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(proxy.api_protocol, None);
        let direct = fallback_options(&base, None, &native, false);
        assert_eq!(direct.session_id, "ses_fallback");
        assert_eq!(direct.cache_tier, crate::prompt_cache::Tier::OneHour);
        assert_eq!(direct.api_protocol.as_deref(), Some("responses"));
        assert_eq!(direct.api_base_url.as_deref(), Some("https://native.example/v1"));
        assert_eq!(direct.reasoning_effort, None);
        // The profile's choice about clips follows the turn to every fallback.
        assert_eq!(proxy.audio_input, crate::settings::AudioInput::Text);
        assert_eq!(direct.audio_input, crate::settings::AudioInput::Text);
    }

    #[test]
    fn fallback_keeps_matching_imported_selection_without_explicit_override() {
        let mut settings = CliproxyApiOptions::default();
        settings.imported = Some(ImportedProfile {
            selected: Some(ImportedSelection { model: Some("model-a".into()), group: Some("team".into()), base_url: Some("http://127.0.0.1:9001".into()), wire: Some(Wire::CodexResponses) }),
            ..Default::default()
        });
        let mut config = Config { kind: ProviderKind::CliProxyApi, model: "model-a".into(), cliproxyapi: Some(Arc::new(settings)), ..Default::default() };
        configure_selection(&mut config, Some("team".into()), None).unwrap();
        let settings = config.cliproxyapi.as_ref().unwrap();
        assert!(settings.selected_route("model-a", Some("team")).is_some());
        assert!(settings.selected_route("model-b", Some("team")).is_none());
        assert!(settings.selected_route("model-a", Some("other")).is_none());
    }

    #[tokio::test]
    async fn a_saved_commandcode_endpoint_resolves_as_a_fallback_with_its_route_and_zdr() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("providers")).unwrap();
        std::fs::write(dir.path().join("providers/.sealed-in-tests"), []).unwrap();
        let store = crate::credentials::EndpointStore::open(&dir.path().join("providers")).unwrap();
        let saved = store.save(None, "Command Code", &Config {
            base_url: crate::COMMANDCODE.into(),
            model: "claude-sonnet-5-5".into(),
            api_key: "cc-fixture-key".into(),
            kind: ProviderKind::CommandCode,
            ..Default::default()
        }).unwrap();
        store.set_route(&saved.id, Some(&crate::models::NativeRoute {
            protocol: Some("messages".into()),
            zdr: false,
            ..Default::default()
        })).unwrap();

        let primary = Config { base_url: "https://api.openai.com/v1".into(), model: "gpt-4o".into(), api_key: "primary-key".into(), ..Default::default() };
        let mut chain = Chain::new(primary, GenerationOptions::default(), vec![FallbackProvider {
            provider: format!("endpoint:{}", saved.id),
            model: "claude-sonnet-5-5".into(),
            provider_group: None,
            api_mode: None,
            base_url: None,
        }]);
        let mut seen = HashSet::new();
        let provider = chain.next(dir.path(), &mut seen).await.expect("the Command Code endpoint resolves");
        assert_eq!(provider.config().kind, ProviderKind::CommandCode);
        assert_eq!(provider.endpoint().path(), "/provider/v1/messages");
        assert_eq!(provider.options().api_protocol.as_deref(), Some("messages"));
        assert!(!provider.options().zdr, "the fallback keeps the endpoint's ZDR posture");
    }

    #[test]
    fn pdf_fallback_requires_document_input_independently_of_vision() {
        let mut chain = Chain::new(Config::default(), GenerationOptions::default(), Vec::new());
        chain.set_pdf(true);
        let refused = Err("model does not advertise PDF input");
        assert_eq!(chain.required.check_route(None), refused);
        for supports_pdf in [None, Some(false)] {
            let images = Model { supports_vision: Some(true), supports_pdf, ..Default::default() };
            assert_eq!(chain.required.check_route(Some(&images)), refused);
        }
        let pdf = Model { supports_vision: Some(false), supports_pdf: Some(true), ..Default::default() };
        assert!(chain.required.check_route(Some(&pdf)).is_ok());
        chain.set_pdf(false);
        assert!(chain.required.check_route(None).is_ok());
    }

    #[test]
    fn provider_routing_policy_validates_merges_and_checks_cost_privacy_and_capabilities() {
        let mut policy = ProviderRoutingPolicy {
            defaults: RoutingRule {
                sort: Some("price".into()),
                ignore: vec!["blocked-provider".into()],
                data_collection: Some("deny".into()),
                free_only: Some(false),
                ..Default::default()
            },
            models: BTreeMap::from([(
                "anthropic/claude-fable-5.1".into(),
                RoutingRule {
                    only: vec!["anthropic".into()],
                    require_parameters: Some(true),
                    ..Default::default()
                },
            )]),
        };
        policy.validate().unwrap();

        // Spelling-tolerant matching handles `openrouter/` prefix and `.` vs `-`.
        let effective = policy.effective_for_model("openrouter/anthropic/claude-fable-5-1");
        assert_eq!(effective.sort.as_deref(), Some("price"));
        assert_eq!(effective.only, vec!["anthropic"]);
        assert_eq!(effective.require_parameters, Some(true));
        assert_eq!(effective.data_collection.as_deref(), Some("deny"));
        let or_json = policy.openrouter_provider_json("openrouter/anthropic/claude-fable-5-1").unwrap();
        assert_eq!(or_json["sort"], "price");
        assert_eq!(or_json["only"], serde_json::json!(["anthropic"]));
        assert_eq!(or_json["require_parameters"], true);
        assert_eq!(or_json["data_collection"], "deny");
        assert!(ProviderRoutingPolicy::default().openrouter_provider_json("any-model").is_none());

        // Validation rejects invalid sort, data_collection, empty slugs, and empty model keys.
        policy.defaults.sort = Some("fastest".into());
        assert!(policy.validate().is_err());
        policy.defaults.sort = Some("latency".into());
        policy.defaults.data_collection = Some("maybe".into());
        assert!(policy.validate().is_err());
        policy.defaults.data_collection = Some("deny".into());
        policy.defaults.only = vec!["   ".into()];
        assert!(policy.validate().is_err());
        policy.defaults.only.clear();
        policy.models.insert("   ".into(), RoutingRule::default());
        assert!(policy.validate().is_err());
        policy.models.remove("   ");

        // RequiredCapabilities rejects explicit `Some(false)` and permits `Some(true)` or `None`.
        let text_only = Model {
            id: "text-only".into(),
            supports_tools: Some(false),
            supports_vision: Some(false),
            supports_reasoning: Some(false),
            supports_structured_output: Some(false),
            free: false,
            ..Default::default()
        };
        assert!(RequiredCapabilities { tools: true, ..Default::default() }.check_model(&text_only).is_err());
        assert!(RequiredCapabilities { images: true, ..Default::default() }.check_model(&text_only).is_err());
        assert!(RequiredCapabilities { reasoning: true, ..Default::default() }.check_model(&text_only).is_err());
        assert!(RequiredCapabilities { structured_output: true, ..Default::default() }.check_model(&text_only).is_err());
        let uncataloged = Model { id: "custom".into(), ..Default::default() };
        assert!(RequiredCapabilities { tools: true, images: true, pdf: false, audio: false, reasoning: true, structured_output: true }.check_model(&uncataloged).is_ok());

        let mut chain = Chain::new(Config::default(), GenerationOptions::default(), Vec::new());
        assert!(chain.required.check_model(&text_only).is_ok());
        chain.set_tools(true);
        assert_eq!(chain.required.check_model(&text_only), Err("model does not advertise tool calling"));
        chain.set_tools(false);
        assert!(chain.required.check_model(&text_only).is_ok());
        chain.set_images(true);
        assert_eq!(chain.required.check_model(&text_only), Err("model does not advertise image input"));
        chain.set_images(false);
        assert!(chain.required.check_model(&text_only).is_ok());
        // A clip moves only to a model whose catalog entry lists audio: unknown is not enough.
        chain.set_audio(true);
        assert_eq!(chain.required.check_model(&uncataloged), Err("model does not advertise audio input"));
        assert_eq!(chain.required.check_model(&text_only), Err("model does not advertise audio input"));
        let hears = Model { id: "hears".into(), supports_audio: Some(true), ..Default::default() };
        assert!(chain.required.check_model(&hears).is_ok());
        // Nor is a route whose catalog has no entry for the model at all.
        assert_eq!(chain.required.check_route(None), Err("model does not advertise audio input"));
        assert!(chain.required.check_route(Some(&hears)).is_ok());
        chain.set_audio(false);
        assert!(chain.required.check_route(None).is_ok());
        assert!(chain.required.check_model(&uncataloged).is_ok());

        // Candidate policy checks free_only (fail-closed for unknown pricing), saved ZDR under
        // data_collection=deny, upstream OpenRouter `only` vs local allowlists, and ignore.
        let route = FallbackProvider { provider: "endpoint:cc-1".into(), model: "text-only".into(), provider_group: None, api_mode: None, base_url: None };
        let cc_cfg = Config { kind: ProviderKind::CommandCode, base_url: crate::COMMANDCODE.into(), model: "text-only".into(), commandcode_env_zdr: None, ..Default::default() };
        let free_policy = ProviderRoutingPolicy { defaults: RoutingRule { free_only: Some(true), ..Default::default() }, ..Default::default() };
        assert!(free_policy.check_candidate(&route, &cc_cfg, Some(&text_only), true).is_err());
        let or_route = FallbackProvider { provider: "endpoint:or-1".into(), model: "anthropic/claude-sonnet-4".into(), provider_group: None, api_mode: None, base_url: None };
        let or_paid = Config { base_url: crate::OPENROUTER.into(), model: "anthropic/claude-sonnet-4".into(), api_key: "sk-or".into(), ..Default::default() };
        assert!(free_policy.check_candidate(&or_route, &or_paid, None, true).is_err(), "unknown OpenRouter pricing must fail closed under free_only");
        let or_free = Config { base_url: crate::OPENROUTER.into(), model: "meta-llama/llama-3:free".into(), api_key: "sk-or".into(), ..Default::default() };
        assert!(free_policy.check_candidate(&or_route, &or_free, None, true).is_ok());
        let local_proxy = Config {
            kind: ProviderKind::CliProxyApi, base_url: "http://127.0.0.1:8317/v1".into(),
            model: "text-only".into(), ..Default::default()
        };
        assert!(free_policy.check_candidate(&route, &local_proxy, Some(&text_only), true).is_err());
        assert!(free_policy.check_candidate(&route, &local_proxy, None, true).is_err());
        let named_free = Model { free: true, ..text_only.clone() };
        assert!(free_policy.check_candidate(&route, &local_proxy, Some(&named_free), true).is_err());
        let cataloged_free = Model { advertised_free: true, ..named_free };
        assert!(free_policy.check_candidate(&route, &local_proxy, Some(&cataloged_free), true).is_ok());

        let zdr_policy = ProviderRoutingPolicy { defaults: RoutingRule { data_collection: Some("deny".into()), ..Default::default() }, ..Default::default() };
        assert!(zdr_policy.check_candidate(&route, &cc_cfg, None, false).is_err(), "saved NativeRoute zdr=false is rejected");
        assert!(zdr_policy.check_candidate(&route, &cc_cfg, None, true).is_ok());

        let allow_policy = ProviderRoutingPolicy { defaults: RoutingRule { only: vec!["anthropic".into()], ..Default::default() }, ..Default::default() };
        assert!(allow_policy.check_candidate(&route, &cc_cfg, None, true).is_err());
        assert!(allow_policy.check_candidate(&or_route, &or_paid, None, true).is_ok(), "OpenRouter enforces upstream `only` providers");
        let ignore_policy = ProviderRoutingPolicy { defaults: RoutingRule { ignore: vec!["cc-1".into()], ..Default::default() }, ..Default::default() };
        assert!(ignore_policy.check_candidate(&route, &cc_cfg, None, true).is_err());

        let labeled_host = Config { base_url: "https://api.Studio.com./v1".into(), ..cc_cfg };
        assert_eq!(
            candidate_slugs(&route, &labeled_host),
            ["endpoint:cc-1", "cc-1", "api.studio.com.", "studio"],
        );
    }

    #[test]
    fn route_classification_covers_protocols_and_auth_families() {
        let local = Provider::new_with_options(
            Config { base_url: "http://127.0.0.1:11434/v1".into(), model: "llama3".into(), api_key: String::new(), ..Default::default() },
            GenerationOptions::default(),
        ).unwrap();
        assert_eq!(local.classify().protocol, ProtocolFamily::ChatCompletions);
        assert_eq!(local.classify().auth_family, AuthFamily::Local);

        let anthropic = Provider::new_with_options(
            Config { base_url: crate::ANTHROPIC.into(), model: "claude-sonnet-4".into(), api_key: "sk-ant-fixture".into(), ..Default::default() },
            GenerationOptions::default(),
        ).unwrap();
        assert_eq!(anthropic.classify().protocol, ProtocolFamily::AnthropicMessages);
        assert_eq!(anthropic.classify().auth_family, AuthFamily::ApiKey);

        let responses = Provider::new_with_options(
            Config { base_url: "https://chatgpt.com/backend-api/codex".into(), model: "gpt-5.3-codex".into(), api_key: String::new(), ..Default::default() },
            GenerationOptions::default(),
        ).unwrap();
        assert_eq!(responses.classify().protocol, ProtocolFamily::Responses);
        assert_eq!(responses.classify().auth_family, AuthFamily::ManagedOAuth);

        let portal = Provider::new_with_options(
            Config { base_url: crate::portal::INFERENCE.into(), model: "nous-auto".into(), api_key: String::new(), ..Default::default() },
            GenerationOptions::default(),
        ).unwrap();
        assert_eq!(portal.classify().auth_family, AuthFamily::ManagedOAuth);

        let proxy = Provider::new_with_options(
            Config { kind: ProviderKind::CliProxyApi, base_url: "http://127.0.0.1:8317/v1".into(), model: "m".into(), api_key: "k".into(), ..Default::default() },
            GenerationOptions::default(),
        ).unwrap();
        assert_eq!(proxy.classify().auth_family, AuthFamily::PluginProxy);
    }

    #[tokio::test]
    async fn chain_honors_profile_routing_policy_and_surfaces_exhaustion_reasons() {
        let profile_a = tempfile::tempdir().unwrap();
        let profile_b = tempfile::tempdir().unwrap();
        for dir in [&profile_a, &profile_b] {
            std::fs::create_dir_all(dir.path().join("providers")).unwrap();
            std::fs::write(dir.path().join("providers/.sealed-in-tests"), []).unwrap();
        }
        let store_a = crate::credentials::EndpointStore::open(&profile_a.path().join("providers")).unwrap();
        let blocked = store_a.save(None, "Blocked", &Config { base_url: "http://127.0.0.1:9001/v1".into(), model: "m-blocked".into(), api_key: "k1".into(), ..Default::default() }).unwrap();
        let allowed = store_a.save(None, "Allowed", &Config { base_url: "http://127.0.0.1:9002/v1".into(), model: "m-allowed".into(), api_key: "k2".into(), ..Default::default() }).unwrap();
        let store_b = crate::credentials::EndpointStore::open(&profile_b.path().join("providers")).unwrap();
        let other_profile = store_b.save(None, "Profile B Only", &Config { base_url: "http://127.0.0.1:9003/v1".into(), model: "m-other".into(), api_key: "k3".into(), ..Default::default() }).unwrap();

        let primary = Config { base_url: "http://127.0.0.1:9000/v1".into(), model: "m-primary".into(), api_key: "kp".into(), ..Default::default() };
        let routing = ProviderRoutingPolicy {
            defaults: RoutingRule { ignore: vec![blocked.id.clone()], ..Default::default() },
            ..Default::default()
        };
        let routes = vec![
            FallbackProvider { provider: format!("endpoint:{}", other_profile.id), model: "m-other".into(), provider_group: None, api_mode: None, base_url: None },
            FallbackProvider { provider: format!("endpoint:{}", blocked.id), model: "m-blocked".into(), provider_group: None, api_mode: None, base_url: None },
            FallbackProvider { provider: format!("endpoint:{}", allowed.id), model: "m-allowed".into(), provider_group: None, api_mode: None, base_url: None },
        ];
        let mut chain = Chain::new(primary.clone(), GenerationOptions::default(), routes.clone()).with_policy(routing.clone());
        let mut seen = HashSet::new();
        let picked = chain.next(profile_a.path(), &mut seen).await.expect("selects profile A's allowed endpoint");
        assert_eq!(picked.config().model, "m-allowed");
        assert!(chain.next(profile_a.path(), &mut seen).await.is_none());

        // When every candidate is ineligible, exhaustion_error reports why none remained.
        let mut exhausted_chain = Chain::new(primary, GenerationOptions::default(), routes[..2].to_vec()).with_policy(routing);
        let mut seen = HashSet::new();
        assert!(exhausted_chain.next(profile_a.path(), &mut seen).await.is_none());
        let message = exhausted_chain.exhaustion_error(anyhow::anyhow!("HTTP 429 rate limited")).to_string();
        assert!(message.contains("unavailable in this profile") && message.contains("blocked by profile routing ignore list"), "{message}");
    }

    fn sealed_profile() -> tempfile::TempDir {
        let profile = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(profile.path().join("providers")).unwrap();
        std::fs::write(profile.path().join("providers/.sealed-in-tests"), []).unwrap();
        profile
    }

    fn saved_route(profile: &Path, model: &str, key: &str) -> String {
        crate::credentials::EndpointStore::open(&profile.join("providers")).unwrap()
            .save(None, "Fixture", &Config {
                base_url: "http://127.0.0.1:9002/v1".into(), model: model.into(),
                api_key: key.into(), ..Default::default()
            }).unwrap().id
    }

    fn commandcode_primary() -> Config {
        Config {
            kind: ProviderKind::CommandCode, base_url: crate::COMMANDCODE.into(),
            model: "primary".into(), api_key: "primary-key".into(), ..Default::default()
        }
    }

    #[tokio::test]
    async fn a_primary_that_starts_is_kept_without_a_switch_notice() {
        let profile = sealed_profile();
        let usable = saved_route(profile.path(), "secondary", "fallback-key");
        let primary = Config {
            base_url: "http://127.0.0.1:9000/v1".into(), model: "primary".into(),
            api_key: "primary-key".into(), ..Default::default()
        };
        let mut chain = Chain::new(primary.clone(), GenerationOptions::default(), vec![
            FallbackProvider { provider: format!("endpoint:{usable}"), model: "secondary".into(), provider_group: None, api_mode: None, base_url: None },
        ]);
        let (events, received) = async_channel::unbounded();
        let picked = chain.start_primary(
            profile.path(), &mut HashSet::new(), primary, GenerationOptions::default(), Some(Wire::AnthropicMessages), &events,
        ).await.unwrap();
        assert_eq!(picked.config().model, "primary");
        assert_eq!(picked.endpoint().path(), "/v1/messages");
        assert!(received.try_recv().is_err(), "a started primary needs no switch notice");
    }

    #[tokio::test]
    async fn a_primary_that_cannot_start_switches_to_the_next_eligible_route() {
        let profile = sealed_profile();
        let usable = saved_route(profile.path(), "secondary", "fallback-key");
        let primary = commandcode_primary();
        // The resolved primary still cannot build its inference client without a key.
        let broken = Config { api_key: String::new(), ..primary.clone() };
        let mut chain = Chain::new(primary.clone(), GenerationOptions::default(), vec![
            FallbackProvider { provider: "endpoint:absent".into(), model: "absent".into(), provider_group: None, api_mode: None, base_url: None },
            FallbackProvider { provider: format!("endpoint:{usable}"), model: "secondary".into(), provider_group: None, api_mode: None, base_url: None },
        ]);
        let (events, received) = async_channel::unbounded();
        let picked = chain.start_primary(
            profile.path(), &mut HashSet::new(), broken, GenerationOptions::default(), None, &events,
        ).await.expect("the second fallback starts");
        let route = crate::media_tools::Route::for_turn(&picked, profile.path(), &primary);
        assert_eq!(route.model, primary.model);
        assert!(route.client.is_none());
        let settings = crate::settings::ProfileSettings {
            image_model: "image".into(), speech_model: "voice".into(), ..Default::default()
        };
        for name in ["vision_analyze", "image_generate", "text_to_speech"] {
            assert!(!crate::media_tools::available(name, &settings, &route, true), "{name}");
        }
        assert_eq!(picked.config().model, "secondary");
        assert!(
            picked.failed_credentials().iter().any(|key| key == "primary-key"),
            "the primary's credentials stay out of the fallback's failure text"
        );
        let crate::Event::Warning(notice) = received.try_recv().unwrap() else { panic!("expected a switch notice") };
        assert!(notice.contains("Could not start the primary provider") && notice.contains("secondary"), "{notice}");
    }

    #[tokio::test]
    async fn a_fallback_keeps_its_own_account_when_the_primary_uses_managed_sign_in() {
        let profile = sealed_profile();
        let usable = saved_route(profile.path(), "secondary", "fallback-key");
        let primary = Config {
            base_url: crate::portal::INFERENCE.into(), model: String::new(), ..Default::default()
        };
        let broken = Config { api_key: "portal-token".into(), ..primary.clone() };
        let mut chain = Chain::new(primary, GenerationOptions::default(), vec![
            FallbackProvider { provider: format!("endpoint:{usable}"), model: "secondary".into(), provider_group: None, api_mode: None, base_url: None },
        ]);
        let (events, _received) = async_channel::unbounded();
        let picked = chain.start_primary(
            profile.path(), &mut HashSet::new(), broken, GenerationOptions::default(), None, &events,
        ).await.unwrap();
        assert_eq!(picked.turn_config().model, "secondary");
        assert_eq!(picked.turn_config().api_key, "fallback-key");
    }

    #[tokio::test]
    async fn a_primary_whose_model_route_fails_switches_to_the_next_eligible_route() {
        let profile = sealed_profile();
        let usable = saved_route(profile.path(), "secondary", "fallback-key");
        // A CLIProxyAPI route resolves after its client is built; no provider plugin is
        // installed in this fixture, so that resolution fails.
        let primary = Config {
            kind: ProviderKind::CliProxyApi, base_url: "http://127.0.0.1:8317/v1".into(),
            model: "primary".into(), api_key: "primary-key".into(), ..Default::default()
        };
        let mut chain = Chain::new(primary.clone(), GenerationOptions::default(), vec![
            FallbackProvider { provider: format!("endpoint:{usable}"), model: "secondary".into(), provider_group: None, api_mode: None, base_url: None },
        ]);
        let (events, _received) = async_channel::unbounded();
        let picked = chain.start_primary(
            profile.path(), &mut HashSet::new(), primary, GenerationOptions::default(), None, &events,
        ).await.expect("the fallback starts after the route fails");
        assert_eq!(picked.config().model, "secondary");
    }

    #[tokio::test]
    async fn a_primary_that_cannot_start_without_an_eligible_route_reports_the_setup_failure() {
        let profile = sealed_profile();
        let primary = commandcode_primary();
        let broken = Config { api_key: String::new(), ..primary.clone() };
        let mut chain = Chain::new(primary.clone(), GenerationOptions::default(), vec![
            FallbackProvider { provider: "endpoint:absent".into(), model: "absent".into(), provider_group: None, api_mode: None, base_url: None },
        ]);
        let (events, received) = async_channel::unbounded();
        let error = match chain.start_primary(
            profile.path(), &mut HashSet::new(), broken, GenerationOptions::default(), None, &events,
        ).await {
            Ok(_) => panic!("no route should start"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains("Enter your Command Code API key"), "{error}");
        assert!(
            error.contains("No eligible fallback route remained") && error.contains("route is unavailable in this profile"),
            "{error}"
        );
        assert!(received.try_recv().is_err(), "no switch notice is sent when no route answers");
    }
}
