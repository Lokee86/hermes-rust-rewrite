use crate::{Entry, History, Status, ToolCall, cliproxyapi};
use anyhow::{Context, Result, anyhow, bail, ensure};
use eventsource_stream::{EventStreamError, Eventsource};
use futures_util::StreamExt;
use reqwest::{Client, RequestBuilder, Response, Url, header::HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

pub const OPENROUTER: &str = "https://openrouter.ai/api/v1";
pub const OPENAI: &str = "https://api.openai.com/v1";
pub const ANTHROPIC: &str = "https://api.anthropic.com/v1";
pub const GOOGLE_AI_STUDIO: &str = "https://generativelanguage.googleapis.com/v1beta/openai";
pub const MARTLLM: &str = "https://api.martllm.com/v1";
pub const HARYAI: &str = "https://api.haryai.com/v1";
pub const TRUSTEDROUTER: &str = "https://api.trustedrouter.com/v1";
pub const CLIPROXYAPI: &str = "http://127.0.0.1:8317/v1";
pub const OPENCODE_GO: &str = "https://opencode.ai/inference/go";
pub const COMMANDCODE: &str = "https://api.commandcode.ai/provider/v1";
pub const DEFAULT_MODEL: &str = "openrouter/free";
/// The model Command Code documents for headless use when none is selected.
const COMMANDCODE_DEFAULT_MODEL: &str = "deepseek/deepseek-v4.1-flash";

const MAX_REPLY_BYTES: usize = 1_048_576;
const MAX_TOOL_CALLS: usize = 8;
const MAX_ARGUMENT_BYTES: usize = 65_536;
const MAX_STREAM_BYTES: usize = 16 * 1_048_576;
const TRANSIENT_RETRY_DELAY: Duration = Duration::from_millis(100);
const MAX_RETRY_WAIT: Duration = Duration::from_millis(300);

mod audio;
mod checkpoints;
pub(crate) mod media;
pub(crate) use checkpoints::RefitRequired;
mod missing_model;
mod inference;
mod limits;
mod dialing;
pub(crate) use responses_reasoning::{clear_opaque_replay, clear_replay};
mod responses_reasoning;

pub(crate) use responses_reasoning::Part as ResponsePart;

#[derive(Clone, Default, PartialEq, Eq)]
pub struct Config {
    pub base_url: String,
    pub model: String,
    pub api_key: String,
    pub kind: ProviderKind,
    pub cliproxyapi: Option<std::sync::Arc<cliproxyapi::CliproxyApiOptions>>,
    /// Headless Command Code retention choice captured with the environment provider.
    pub commandcode_env_zdr: Option<bool>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    #[default]
    Auto,
    #[serde(rename = "cliproxyapi")]
    CliProxyApi,
    #[serde(rename = "opencode_go")]
    OpenCodeGo,
    #[serde(rename = "commandcode")]
    CommandCode,
    /// Invalid environment choice. Keep it distinct from Auto even without startup validation.
    #[serde(skip_deserializing)]
    Unavailable,
    #[serde(untagged)]
    Plugin(crate::model_provider::PluginId),
}

impl ProviderKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::CliProxyApi => "cliproxyapi",
            Self::OpenCodeGo => "opencode_go",
            Self::CommandCode => "commandcode",
            Self::Plugin(id) => id.as_str(),
            Self::Unavailable => "unavailable",
        }
    }

    pub fn is_plugin(self) -> bool {
        matches!(self, Self::Plugin(_) | Self::Unavailable)
    }

    pub fn is_auto(&self) -> bool {
        *self == Self::Auto
    }

    pub fn is_opencode_go(&self) -> bool {
        *self == Self::OpenCodeGo
    }

    pub fn is_commandcode(&self) -> bool {
        *self == Self::CommandCode
    }

    /// Kinds that select a native protocol per model from a provider catalog.
    pub fn uses_catalog_route(&self) -> bool {
        matches!(self, Self::OpenCodeGo | Self::CommandCode)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Protocol {
    OpenAi,
    Anthropic,
    Responses,
}

impl Protocol {
    pub(crate) fn path(self) -> &'static str {
        match self {
            Self::OpenAi => "/chat/completions",
            Self::Anthropic => "/messages",
            Self::Responses => "/responses",
        }
    }
}

impl Config {
    pub fn from_env() -> Self {
        Self::from_profile_env(crate::Session::default_dir().ok().as_deref())
    }

    pub fn from_profile_env(profile: Option<&std::path::Path>) -> Self {
        if crate::environment::var_os("MERCURY_PROVIDER_KIND").is_none()
            && crate::environment::var_os("MERCURY_BASE_URL").is_none()
            && let Some(entry) = profile.into_iter().flat_map(crate::models::configured_cliproxyapi)
                .find(|entry| entry.preferred)
        {
            let mut config = entry.config;
            if let Some(model) = crate::environment::var("MERCURY_MODEL").ok().flatten() {
                config.model = model;
            }
            return config;
        }
        let Ok(requested) = crate::environment::var("MERCURY_PROVIDER_KIND") else {
            return Self { kind: ProviderKind::Unavailable, ..Self::default() };
        };
        let kind = match requested.as_deref() {
            Some("cliproxyapi") => ProviderKind::CliProxyApi,
            Some("opencode_go") => ProviderKind::OpenCodeGo,
            Some("commandcode") => ProviderKind::CommandCode,
            None | Some("auto") => ProviderKind::Auto,
            Some(id) => return Self::from_plugin_env(id),
        };
        let base_url = crate::environment::var("MERCURY_BASE_URL").ok().flatten().unwrap_or_else(|| match kind {
            ProviderKind::Plugin(_) | ProviderKind::Unavailable => unreachable!(),
            ProviderKind::Auto => crate::portal::INFERENCE.into(),
            ProviderKind::CliProxyApi => CLIPROXYAPI.into(),
            ProviderKind::OpenCodeGo => OPENCODE_GO.into(),
            ProviderKind::CommandCode => COMMANDCODE.into(),
        });
        // A custom endpoint must explicitly opt into its own credential. In
        // particular, never forward an official service's key to a local proxy.
        let mut key = crate::environment::var("MERCURY_API_KEY").ok().flatten();
        if key.is_none() && (kind.is_auto() || kind.is_opencode_go() || kind.is_commandcode()) {
            key = official_key_env(&base_url)
                .and_then(|name| std::env::var(name).ok())
                .or_else(|| {
                    // Command Code's CLI also reads these names.
                    if kind.is_commandcode() {
                        ["COMMAND_CODE_API_KEY", "CMD_API_KEY", "COMMANDCODE_API_KEY"]
                            .into_iter()
                            .find_map(|name| std::env::var(name).ok())
                    } else {
                        None
                    }
                });
        }
        let default_model = match kind {
            ProviderKind::Plugin(_) | ProviderKind::Unavailable => unreachable!(),
            ProviderKind::CliProxyApi | ProviderKind::OpenCodeGo => "",
            ProviderKind::CommandCode => COMMANDCODE_DEFAULT_MODEL,
            ProviderKind::Auto if base_url.trim_end_matches('/') == OPENROUTER => DEFAULT_MODEL,
            ProviderKind::Auto => crate::portal::AUTO_MODEL,
        };
        Self {
            base_url,
            model: crate::environment::var("MERCURY_MODEL").ok().flatten().unwrap_or_else(|| default_model.into()),
            api_key: key.unwrap_or_default(),
            kind,
            commandcode_env_zdr: kind.is_commandcode().then(commandcode_zdr_env).flatten(),
            cliproxyapi: (kind == ProviderKind::CliProxyApi).then(cliproxyapi::CliproxyApiOptions::from_env)
                .flatten().map(std::sync::Arc::new),
        }
    }

    fn from_plugin_env(id: &str) -> Self {
        let Ok(id) = crate::model_provider::PluginId::lookup(id) else {
            return Self { kind: ProviderKind::Unavailable, ..Self::default() };
        };
        let plugin = id.provider();
        let base_url = crate::environment::var("MERCURY_BASE_URL").unwrap_or(Some(String::new()))
            .unwrap_or_else(|| plugin.base_url.into());
        let key = if base_url == plugin.base_url {
            crate::environment::var("MERCURY_API_KEY").unwrap_or(Some(String::new()))
                .or_else(|| std::env::var(plugin.key_env).ok())
        } else { None };
        Self {
            kind: ProviderKind::Plugin(id),
            base_url,
            model: crate::environment::var("MERCURY_MODEL").ok().flatten().unwrap_or_default(),
            api_key: key.unwrap_or_default(),
            ..Self::default()
        }
    }

    pub fn validate(&self) -> Result<()> {
        if let ProviderKind::Plugin(id) = self.kind {
            let key = self.api_key.trim();
            ensure!(!key.is_empty() && (id.provider().accepts_key)(key), "Enter a valid API key for {}. Subscription tokens are unsupported.", id.provider().name);
        }
        if self.kind == ProviderKind::CliProxyApi && let Some(settings) = &self.cliproxyapi {
            settings.validate(&self.api_key)?;
        }
        let url = self.validated_base_url()?;
        ensure!(!self.model.trim().is_empty(), "Enter a model ID");
        ensure!(
            HeaderValue::from_str(self.api_key.trim()).is_ok(),
            "The provider API key contains invalid characters"
        );
        if self.kind.is_opencode_go() {
            ensure!(
                !self.api_key.trim().is_empty(),
                "Enter your OpenCode Go API key in Provider settings"
            );
        }
        if self.kind.is_auto() && matches!(
            url.host_str(),
            Some(
                "openrouter.ai"
                    | "api.openai.com"
                    | "api.anthropic.com"
                    | "generativelanguage.googleapis.com"
                    | "api.martllm.com"
                    | "api.haryai.com"
                    | "api.trustedrouter.com"
            )
        ) {
            ensure!(
                !self.api_key.trim().is_empty(),
                "Enter your provider API key in Provider settings"
            );
        }
        Ok(())
    }

    pub(crate) fn validated_base_url(&self) -> Result<Url> {
        match self.kind {
            ProviderKind::Plugin(id) => {
                ensure!(self.base_url == id.provider().base_url, "Model provider endpoint is fixed");
                validate_url(&self.base_url)
            }
            ProviderKind::Unavailable => bail!("Unavailable model provider. Check MERCURY_PROVIDER_KIND"),
            ProviderKind::Auto => validate_url(&self.base_url),
            ProviderKind::CliProxyApi => cliproxyapi::validate_url(&self.base_url),
            ProviderKind::OpenCodeGo => self.opencode_go_base(),
            ProviderKind::CommandCode => self.commandcode_base(),
        }
    }

    /// Command Code's base URL. The documented gateway is `…/provider/v1`; the bare host and a
    /// trailing slash are accepted as compatibility spellings. A compatible proxy keeps the path
    /// it was given.
    pub fn commandcode_base(&self) -> Result<Url> {
        let mut url = validate_url(&self.base_url)?;
        let path = url.path().trim_end_matches('/').to_owned();
        if url.host_str() == Some("api.commandcode.ai") {
            let canonical = match path.as_str() {
                "" | "/provider/v1" | "/provider" => "/provider/v1",
                _ => bail!("Use the Command Code base URL {COMMANDCODE}"),
            };
            url.set_path(canonical);
        } else {
            // A compatible proxy keeps the path it was given; a bare host is the root.
            url.set_path(if path.is_empty() { "/" } else { &path });
        }
        Ok(url)
    }

    fn commandcode_url(&self, suffix: &str) -> Result<Url> {
        let mut url = self.commandcode_base()?;
        let base = url.path().trim_end_matches('/');
        url.set_path(&format!("{base}{suffix}"));
        Ok(url)
    }

    pub fn commandcode_catalog_url(&self) -> Result<Url> {
        self.commandcode_url("/models")
    }

    /// The native endpoint for a Command Code model protocol. All three wires live directly
    /// under the provider base, so the endpoint is `{base}{Protocol::path()}`.
    fn commandcode_native_endpoint(&self, protocol: Option<&str>) -> Result<(Protocol, Url)> {
        let protocol = match protocol {
            Some("responses") => Protocol::Responses,
            Some("messages") => Protocol::Anthropic,
            // chat-completions and unknown protocols use Chat Completions.
            _ => Protocol::OpenAi,
        };
        let url = self.commandcode_url(protocol.path())?;
        Ok((protocol, url))
    }

    /// OpenCode Go's base URL. The documented gateway is `…/inference/go`; the older
    /// `…/zen/go/v1` path is accepted as a compatibility alias. A custom proxy keeps the
    /// path it was given.
    pub fn opencode_go_base(&self) -> Result<Url> {
        let mut url = validate_url(&self.base_url)?;
        let path = url.path().trim_end_matches('/').to_owned();
        if url.host_str() == Some("opencode.ai") {
            let canonical = match path.as_str() {
                "" | "/inference/go" | "/zen/go" | "/zen/go/v1" => "/inference/go",
                _ => bail!("Use the OpenCode Go base URL {OPENCODE_GO}"),
            };
            url.set_path(canonical);
        } else {
            url.set_path(if path.is_empty() { "/" } else { &path });
        }
        Ok(url)
    }

    fn opencode_go_url(&self, suffix: &str) -> Result<Url> {
        let mut url = self.opencode_go_base()?;
        let base = url.path().trim_end_matches('/');
        url.set_path(&format!("{base}{suffix}"));
        Ok(url)
    }

    pub fn opencode_go_catalog_url(&self) -> Result<Url> {
        self.opencode_go_url("/v1/models")
    }

    pub fn opencode_go_usage_url(&self) -> Result<Url> {
        self.opencode_go_url("/v1/usage")
    }

    /// The native endpoint for a catalog model protocol. A catalog `base_url` is used only
    /// when it stays on the configured host; otherwise the documented gateway grammar wins.
    /// `interactions` and `generate-content` fall back to Chat Completions translation.
    fn opencode_go_native_endpoint(
        &self,
        protocol: Option<&str>,
        catalog_base: Option<&str>,
    ) -> Result<(Protocol, Url)> {
        let (protocol, prefix, suffix, native) = match protocol {
            Some("responses") => (Protocol::Responses, "/openai/v1", "/responses", true),
            Some("messages") => (Protocol::Anthropic, "/anthropic/v1", "/messages", true),
            Some("chat-completions") => (Protocol::OpenAi, "/openai/v1", "/chat/completions", true),
            Some("interactions") | Some("generate-content") | None => {
                (Protocol::OpenAi, "/openai/v1", "/chat/completions", false)
            }
            Some(_) => (Protocol::OpenAi, "/openai/v1", "/chat/completions", false),
        };
        let documented = self.opencode_go_base()?;
        let catalog = native.then_some(catalog_base).flatten()
            .and_then(|raw| Url::parse(raw.trim()).ok())
            .filter(|candidate| {
                candidate.scheme() == "https" || (is_loopback(candidate) && candidate.scheme() == "http")
            })
            .filter(|candidate| {
                candidate.host_str() == documented.host_str()
                    && candidate.port_or_known_default() == documented.port_or_known_default()
            })
            .map(|mut candidate| {
                let path = candidate.path().trim_end_matches('/').to_owned();
                candidate.set_path(&path);
                candidate
            });
        let mut url = if let Some(catalog) = catalog {
            catalog
        } else {
            let mut base = documented;
            let path = base.path().trim_end_matches('/').to_owned();
            base.set_path(&format!("{path}{prefix}"));
            base
        };
        let path = url.path().trim_end_matches('/');
        if !path.ends_with(suffix) {
            url.set_path(&format!("{path}{suffix}"));
        }
        Ok((protocol, url))
    }

    /// Check the selected route without discovering models or contacting the provider.
    pub fn validate_model_route(&self, group: Option<&str>) -> Result<()> {
        self.validate()?;
        self.inference_billing_key(group)?;
        Ok(())
    }

    fn inference_billing_key(&self, group: Option<&str>) -> Result<Option<&str>> {
        if self.kind != ProviderKind::CliProxyApi {
            return Ok(None);
        }
        let Some(settings) = self.cliproxyapi.as_deref() else {
            return Ok(None);
        };
        settings.require_group(group)?;
        if settings.billing.is_some() {
            return settings.inference_billing_key(group).map(Some);
        }
        settings.source_client_key(&self.api_key)?;
        Ok(None)
    }

    pub fn credential_values(&self) -> impl Iterator<Item = &str> {
        let extra = self.cliproxyapi.iter().flat_map(|settings| settings.secrets());
        std::iter::once(self.api_key.as_str()).chain(extra).map(str::trim).filter(|key| !key.is_empty())
    }

    pub fn contains_credential(&self, text: &str) -> bool {
        self.credential_values().any(|key| text.contains(key))
    }

    /// Validate and resolve an OpenAI-compatible provider route.
    pub fn openai_chat_url(&self) -> Result<Url> {
        self.validate()?;
        let (protocol, url) = self.endpoint()?;
        ensure!(protocol == Protocol::OpenAi, "profile requires an OpenAI-compatible inference endpoint");
        Ok(url)
    }

    fn endpoint(&self) -> Result<(Protocol, Url)> {
        self.endpoint_for_group(None, true)
    }

    fn endpoint_for_group(&self, group: Option<&str>, inference: bool) -> Result<(Protocol, Url)> {
        let mut url =
            Url::parse(self.base_url.trim()).map_err(|_| anyhow!("Invalid provider URL"))?;
        let path = url.path().trim_end_matches('/').to_owned();
        if self.kind == ProviderKind::CliProxyApi {
            let settings = self.cliproxyapi.as_deref();
            if inference
                && let Some(explicit) = settings
                    .and_then(|settings| settings.selected_route(&self.model, group))
                    .and_then(|route| route.base_url.as_deref())
            {
                let base = cliproxyapi::validate_url(explicit)?;
                return Ok((Protocol::OpenAi, cliproxyapi::url(&base, Protocol::OpenAi.path())));
            }
            let base = settings.and_then(|settings| settings.billing.as_ref())
                .map_or(self.base_url.as_str(), |billing| billing.base_url.as_str());
            return Ok((Protocol::OpenAi, cliproxyapi::url(&cliproxyapi::root(base)?, "/v1/chat/completions")));
        }
        if self.kind.is_opencode_go() {
            // Native protocol routing is chosen per selected model in `Provider::build`.
            return self.opencode_go_native_endpoint(None, None);
        }
        if self.kind.is_commandcode() {
            // Native protocol routing is chosen per selected model in `Provider::build`.
            return self.commandcode_native_endpoint(None);
        }
        if let ProviderKind::Plugin(id) = self.kind {
            let protocol = match id.provider().wire {
                crate::model_provider::Wire::Messages => Protocol::Anthropic,
                crate::model_provider::Wire::ChatCompletions => Protocol::OpenAi,
            };
            url.set_path(&format!("{path}{}", protocol.path()));
            return Ok((protocol, url));
        }
        if is_codex_subscription_url(&url) {
            let path = if path.ends_with("/responses") { path } else { format!("{path}/responses") };
            url.set_path(&path);
            return Ok((Protocol::Responses, url));
        }
        // Anthropic-compatible gateways (MiniMax OAuth: https://api.minimax.io/anthropic).
        if path.ends_with("/anthropic") {
            url.set_path(&format!("{path}/v1/messages"));
            return Ok((Protocol::Anthropic, url));
        }
        let path = path.as_str();
        let protocol = if url.host_str() == Some("api.anthropic.com") || path.ends_with("/messages")
        {
            Protocol::Anthropic
        } else {
            Protocol::OpenAi
        };
        let suffix = protocol.path();
        let path = if path.ends_with(suffix) {
            path.to_owned()
        } else {
            let base = if path.is_empty() { "/v1" } else { path };
            format!("{base}{suffix}")
        };
        url.set_path(&path);
        Ok((protocol, url))
    }
}

pub(crate) fn validate_url(raw: &str) -> Result<Url> {
    let url = parse_url(raw)?;
    ensure!(
        url.scheme() == "https" || (is_loopback(&url) && url.scheme() == "http"),
        "Use HTTPS or an HTTP loopback address"
    );
    Ok(url)
}

pub(crate) fn parse_url(raw: &str) -> Result<Url> {
    let url = Url::parse(raw.trim()).map_err(|_| anyhow!("Invalid provider URL"))?;
    ensure!(url.host_str().is_some(), "Enter a provider URL with a host");
    ensure!(
        url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "Use a provider base URL without credentials, query, or fragment"
    );
    Ok(url)
}

fn is_codex_subscription_url(url: &Url) -> bool {
    url.host_str() == Some("chatgpt.com") && url.path().starts_with("/backend-api/codex")
}

fn is_trustedrouter(url: &Url) -> bool {
    url.host_str() == Some("api.trustedrouter.com")
}

fn is_loopback(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    host.eq_ignore_ascii_case("localhost")
        || host
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn official_key_env(base_url: &str) -> Option<&'static str> {
    let url = Url::parse(base_url.trim()).ok()?;
    if url.scheme() != "https"
        || url.port_or_known_default() != Some(443)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    match (url.host_str()?, url.path().trim_end_matches('/')) {
        ("openrouter.ai", "/api/v1" | "/api/v1/chat/completions") => Some("OPENROUTER_API_KEY"),
        ("api.openai.com", "" | "/v1" | "/v1/chat/completions") => Some("OPENAI_API_KEY"),
        ("api.anthropic.com", "" | "/v1" | "/v1/messages") => Some("ANTHROPIC_API_KEY"),
        (
            "generativelanguage.googleapis.com",
            "/v1beta/openai" | "/v1beta/openai/chat/completions",
        ) => Some("GEMINI_API_KEY"),
        ("api.martllm.com", "/v1" | "/v1/chat/completions") => Some("MARTLLM_API_KEY"),
        ("api.haryai.com", "/v1" | "/v1/chat/completions") => Some("HARYAI_API_KEY"),
        ("api.trustedrouter.com", "/v1" | "/v1/chat/completions") => Some("TRUSTEDROUTER_API_KEY"),
        ("opencode.ai", "/inference/go" | "/zen/go" | "/zen/go/v1") => Some("OPENCODE_GO_API_KEY"),
        ("api.commandcode.ai", "/provider/v1" | "/provider") => Some("COMMAND_CODE_API_KEY"),
        _ => None,
    }
}

#[cfg(test)]
pub(crate) fn messages(history: &History, directory: &std::path::Path) -> Result<Vec<Value>> {
    conversation_messages(history, directory, None)
}

pub(crate) const SYSTEM_PROMPT: &str = "You are Mercury, a helpful desktop agent. Use available tools when needed to answer accurately or complete the user's request. Report actual tool results. Respect a tool denial and do not request the denied action again in the same turn. Do not claim to have read or changed files without a successful tool result.";

pub(crate) fn conversation_messages(history: &History, directory: &std::path::Path, route: Option<&str>) -> Result<Vec<Value>> {
    let mut messages = vec![
        json!({"role":"system","content":SYSTEM_PROMPT}),
    ];
    let mut skipped = 0;
    if let Some(summary) = history.active_summary() {
        skipped = summary.through;
        messages.push(json!({"role":"user","content":format!("[Summary of the earlier part of this conversation, written to fit the model's context. It is background, not a new request.]\n{}", summary.text)}));
        messages.push(json!({"role":"assistant","content":"Understood. I will continue from there."}));
    }
    let remaining = &history.turns[skipped.min(history.turns.len())..];
    let latest_turn = remaining.len().saturating_sub(1);
    for (turn_index, turn) in remaining.iter().enumerate() {
        let current_turn = turn_index == latest_turn;
        // A running turn maps one entry to one message; callers rely on that.
        let stopped = match turn.status {
            Status::Complete | Status::Running => None,
            Status::Interrupted => Some("[The user stopped this reply before it finished.]"),
            Status::Failed(_) => Some("[This reply failed before it finished.]"),
        };
        let mut batch = replay::Batch::default();
        let prompt = if turn.context.is_empty() { std::borrow::Cow::Borrowed(turn.prompt.as_str()) } else { std::borrow::Cow::Owned(format!("{}{}", turn.prompt, turn.context)) };
        messages.push(json!({"role":"user","content":crate::Attachment::user_content(directory,&prompt,&turn.attachments)?}));
        for entry in &turn.entries {
            match entry {
                Entry::User { text } => {
                    batch.finish(&mut messages);
                    messages.push(json!({"role":"user","content":text}));
                }
                Entry::Assistant { text, calls, continuation } => {
                    if stopped.is_some() {
                        batch.finish(&mut messages);
                        // A reply cut off while streaming can hold arguments that are not JSON yet.
                        if !replay::complete_message(text, calls) {
                            if !text.trim().is_empty() { messages.push(json!({"role":"assistant","content":text})); }
                            continue;
                        }
                        batch.begin(calls);
                    }
                    let mut value = json!({"role":"assistant","content":text});
                    let same_route = continuation.as_ref().is_some_and(|saved| route == Some(saved.route.as_str()));
                    if let Some(saved) = continuation {
                        if same_route && !saved.reasoning_content.is_empty() {
                            value["reasoning_content"] = Value::String(saved.reasoning_content.clone());
                        }
                        responses_reasoning::attach(&mut value, &saved.parts, same_route, current_turn);
                    }
                    if !calls.is_empty() {
                        let extra_map = continuation
                            .as_ref()
                            .filter(|_| same_route)
                            .map(|saved| &saved.call_extra_content);
                        value["tool_calls"] = calls.iter().map(|call| {
                            let mut entry = json!({"id":call.id,"type":"function","function":{"name":call.name,"arguments":call.arguments}});
                            if let Some(extra) = extra_map.and_then(|map| map.get(&call.id)) {
                                entry["extra_content"] = extra.clone();
                            }
                            entry
                        }).collect();
                    }
                    messages.push(value);
                }
                Entry::Tool { id, name, result, content, .. } => {
                    let slot = if stopped.is_some() {
                        let Some(slot) = batch.slot(id) else { continue };
                        Some(slot)
                    } else { None };
                    let mut message = json!({"role":"tool","tool_call_id":id,"content":result});
                    if let Some(content) = content {
                        message["tool_media"] = content.parts(directory)?;
                    } else if let Some(legacy) = crate::tool_media::legacy_parts(name, result, directory) {
                        let (summary, parts) = legacy?;
                        message["content"] = Value::String(summary);
                        message["tool_media"] = parts;
                    }
                    match slot {
                        Some(slot) => *slot = Some(message),
                        None => messages.push(message),
                    }
                }
            }
        }
        if let Some(note) = stopped {
            batch.finish(&mut messages);
            match messages.last_mut() {
                Some(last) if last["role"] == "assistant" && last.get("tool_calls").is_none() => {
                    let text = last["content"].as_str().unwrap_or_default();
                    last["content"] = Value::String(format!("{text}\n\n{note}"));
                }
                _ => messages.push(json!({"role":"assistant","content":note})),
            }
        }
    }
    Ok(messages)
}

mod replay;

/// Anthropic reuses a prompt prefix it was asked to cache: the tools and system prompt, then the
/// conversation up to each of the last two user messages (the previous round's end and this one's).
fn cache_anthropic_prefix(body: &mut Value, tier: crate::prompt_cache::Tier) {
    let mark = tier.mark();
    if let Some(text) = body["system"].as_str().filter(|text| !text.is_empty()) {
        body["system"] = json!([{"type":"text","text":text,"cache_control":mark}]);
    }
    if let Some(tool) = body["tools"].as_array_mut().and_then(|tools| tools.last_mut()) {
        tool["cache_control"] = mark.clone();
    }
    let users = body["messages"].as_array_mut().into_iter().flatten().rev().filter(|message| message["role"] == "user");
    for message in users.take(2) {
        if let Some(block) = message["content"].as_array_mut().and_then(|content| content.last_mut()) {
            block["cache_control"] = mark.clone();
        }
    }
}

/// Whether OpenRouter takes cache marks for this model: its Anthropic models do.
fn openrouter_marks(endpoint: &Url, model: &str) -> bool {
    model.contains("claude") && endpoint.host_str() == Some("openrouter.ai")
}

/// The same models behind OpenRouter take the marks on OpenAI-style text parts.
fn cache_openrouter_prefix(endpoint: &Url, body: &mut Value, tier: crate::prompt_cache::Tier) {
    if !openrouter_marks(endpoint, body["model"].as_str().unwrap_or_default()) {
        return;
    }
    let mark = tier.mark();
    let messages = body["messages"].as_array_mut().map(Vec::as_mut_slice).unwrap_or_default();
    let last_user = messages.iter().rposition(|message| message["role"] == "user");
    for (index, message) in messages.iter_mut().enumerate() {
        if (index == 0 || Some(index) == last_user) && let Some(text) = message["content"].as_str().filter(|text| !text.is_empty()) {
            message["content"] = json!([{"type":"text","text":text,"cache_control":mark.clone()}]);
        }
    }
}

fn anthropic_body(model: &str, messages: Vec<Value>, tools: &[Value]) -> Result<Value> {
    let mut system = Vec::new();
    let mut native: Vec<Value> = Vec::new();
    for message in messages {
        let role = message["role"]
            .as_str()
            .ok_or_else(|| anyhow!("Invalid conversation role"))?;
        let text = message["content"].as_str().unwrap_or("");
        let (role, mut content) = match role {
            "system" | "developer" => {
                if !text.is_empty() {
                    system.push(text.to_owned());
                }
                continue;
            }
            "user" => ("user", crate::attachment::anthropic_user_content(&message["content"])?),
            "assistant" => {
                let mut content = Vec::new();
                if !text.is_empty() {
                    content.push(json!({"type":"text","text":text}));
                }
                for call in message["tool_calls"].as_array().into_iter().flatten() {
                    let arguments = call["function"]["arguments"].as_str().unwrap_or("{}");
                    let input: Value = serde_json::from_str(arguments)
                        .map_err(|_| anyhow!("Saved tool arguments are invalid JSON"))?;
                    ensure!(input.is_object(), "Saved tool arguments must be an object");
                    content.push(json!({"type":"tool_use","id":call["id"],"name":call["function"]["name"],"input":input}));
                }
                if content.is_empty() {
                    continue;
                }
                ("assistant", content)
            }
            "tool" => {
                let is_error = message["tool_media"]["is_error"] == true || serde_json::from_str::<Value>(text)
                    .ok()
                    .is_some_and(|result| result.get("error").is_some());
                let content = if message["tool_media"].is_object() {
                    json!(crate::tool_media::provider_parts(&message["tool_media"], Protocol::Anthropic))
                } else { json!(text) };
                (
                    "user",
                    vec![
                        json!({"type":"tool_result","tool_use_id":message["tool_call_id"],"content":content,"is_error":is_error}),
                    ],
                )
            }
            _ => bail!("Unsupported conversation role"),
        };
        if let Some(previous) = native
            .last_mut()
            .filter(|previous| previous["role"] == role)
        {
            // Parallel results belong in one user message, before following text.
            previous["content"]
                .as_array_mut()
                .expect("native content array")
                .append(&mut content);
        } else {
            native.push(json!({"role":role,"content":content}));
        }
    }
    let mut native_tools = Vec::with_capacity(tools.len());
    for tool in tools {
        let function = &tool["function"];
        ensure!(
            tool["type"] == "function"
                && function["name"].is_string()
                && function["parameters"].is_object(),
            "Invalid registered tool schema"
        );
        native_tools.push(json!({"name":function["name"],"description":function["description"],"input_schema":function["parameters"]}));
    }
    let mut body = json!({"model":model,"system":system.join("\n\n"),"messages":native,"max_tokens":8192,"stream":true});
    if !native_tools.is_empty() {
        body["tools"] = json!(native_tools);
    }
    Ok(body)
}

#[derive(Deserialize)]
struct Chunk {
    #[serde(default)]
    choices: Vec<Choice>,
    error: Option<Value>,
    usage: Option<Value>,
}
#[derive(Deserialize)]
struct Choice {
    index: usize,
    #[serde(default)]
    delta: Delta,
    finish_reason: Option<String>,
}
#[derive(Default, Deserialize)]
struct Delta {
    reasoning_content: Option<String>,
    content: Option<String>,
    refusal: Option<String>,
    tool_calls: Option<Vec<CallDelta>>,
    #[serde(flatten)]
    other: BTreeMap<String, Value>,
}
#[derive(Deserialize)]
struct CallDelta {
    index: Option<usize>,
    id: Option<String>,
    function: Option<FunctionDelta>,
    extra_content: Option<Value>,
}
#[derive(Deserialize)]
struct FunctionDelta {
    name: Option<String>,
    arguments: Option<String>,
}

fn delta_reasoning<'a>(delta: &'a Delta, field: &str) -> Option<&'a str> {
    if field == "reasoning_content" {
        delta.reasoning_content.as_deref()
    } else {
        delta.other.get(field).and_then(Value::as_str)
    }
}

#[derive(Default)]
struct OpenAiStream {
    cache_refresh: bool,
    reasoning_content: Option<String>,
    reasoning_field: String,
    calls: BTreeMap<usize, ToolCall>,
    call_extra_content: BTreeMap<usize, Value>,
    last_call: Option<usize>,
    has_indexed_call: bool,
    finish: Option<String>,
    content_bytes: usize,
    usage: Option<crate::usage::Usage>,
}

impl OpenAiStream {
    fn accept_call(&mut self, part: CallDelta) -> Result<()> {
        let index = match (part.index, part.id.as_deref().filter(|id| !id.is_empty())) {
            (Some(index), _) => {
                self.has_indexed_call = true;
                index
            }
            (None, Some(id)) => {
                self.calls.iter().find(|(_, call)| call.id == id)
                    .map(|(idx, _)| *idx)
                    .unwrap_or_else(|| self.calls.keys().next_back().map_or(0, |last| last + 1))
            }
            (None, None) => self.last_call.context("Tool call fragment has no preceding call")?,
        };
        ensure!(index < MAX_TOOL_CALLS, "Too many tool calls in one response");
        self.last_call = Some(index);
        let call = self.calls.entry(index).or_insert_with(empty_call);
        if let Some(id) = part.id && call.id != id {
            call.id.push_str(&id);
        }
        if let Some(function) = part.function {
            if let Some(name) = function.name {
                call.name.push_str(&name);
            }
            if let Some(arguments) = function.arguments {
                call.arguments.push_str(&arguments);
            }
        }
        if let Some(extra) = part.extra_content {
            let encoded = serde_json::to_string(&extra)?;
            ensure!(
                encoded.len() <= MAX_ARGUMENT_BYTES,
                "Tool request exceeded the maximum size"
            );
            self.call_extra_content.insert(index, extra);
        }
        check_call_size(call)
    }

    fn accept(&mut self, data: &str, emit: &mut impl FnMut(&str) -> Result<()>) -> Result<bool> {
        if data.trim() == "[DONE]" {
            return Ok(true);
        }
        let chunk: Chunk =
            serde_json::from_str(data).map_err(|_| anyhow!("Invalid provider stream event"))?;
        if chunk.error.is_some() {
            let event: Value = serde_json::from_str(data).map_err(|_| anyhow!("Invalid provider stream event"))?;
            return Err(provider_error(&event));
        }
        if let Some(usage) = chunk.usage.as_ref().and_then(crate::usage::Usage::chat) {
            self.usage = Some(usage);
        }
        for choice in chunk.choices.into_iter().filter(|choice| choice.index == 0) {
            let field = if self.reasoning_field.is_empty() {
                "reasoning_content"
            } else {
                self.reasoning_field.as_str()
            };
            if let Some(finish) = self.finish.as_ref() {
                // Routers can send a usage/metadata frame with choice 0 after
                // the final delta, before [DONE]. It must not change the reply.
                let empty = choice.delta.reasoning_content.as_deref().unwrap_or_default().is_empty()
                    && delta_reasoning(&choice.delta, field).unwrap_or_default().is_empty()
                    && choice.delta.content.as_deref().unwrap_or_default().is_empty()
                    && choice.delta.refusal.as_deref().unwrap_or_default().is_empty()
                    && choice.delta.tool_calls.as_ref().is_none_or(Vec::is_empty);
                ensure!(empty && choice.finish_reason.as_ref().is_none_or(|next| next == finish),
                    "Provider sent conflicting response data after its finish reason");
                continue;
            }
            if let Some(part) = delta_reasoning(&choice.delta, field).map(str::to_owned) {
                let saved = self.reasoning_content.get_or_insert_with(String::new);
                ensure!(saved.len() + part.len() <= MAX_REPLY_BYTES, "Provider continuation exceeded the maximum size");
                saved.push_str(&part);
            }
            for text in [choice.delta.content, choice.delta.refusal]
                .into_iter()
                .flatten()
            {
                emit_text(&mut self.content_bytes, &text, emit)?;
            }
            for part in choice.delta.tool_calls.unwrap_or_default() {
                self.accept_call(part)?;
            }
            if choice.finish_reason.is_some() {
                self.finish = choice.finish_reason;
            }
        }
        Ok(false)
    }

    fn finish(self) -> Result<Vec<ToolCall>> {
        match self.finish.as_deref() {
            Some("stop") if self.calls.is_empty() && self.content_bytes > 0 => Ok(Vec::new()),
            // AI Studio ends indexless calls with stop. Indexed calls still need tool_calls.
            Some("stop") if !self.has_indexed_call && !self.calls.is_empty() => valid_calls(self.calls.into_values().collect()),
            Some("tool_calls") if !self.calls.is_empty() => {
                valid_calls(self.calls.into_values().collect())
            }
            Some("length") if self.cache_refresh => Ok(Vec::new()),
            Some("length") => {
                bail!("Provider reached its output token limit; the response is incomplete")
            }
            Some("content_filter") => {
                bail!("Provider stopped the response because of its content filter")
            }
            // Command Code answers HTTP 200 with `finish_reason: "error"` when an upstream
            // fails mid-stream. Treat it as retryable (partial text is already kept), not as a
            // permanent failure that would disable fallback.
            Some("error") => Err(transient("The provider failed mid-response; retrying is safe")),
            Some(reason) => bail!(
                "Provider ended with {} before returning a usable answer",
                safe_label(reason)
            ),
            None => Err(transient("Provider disconnected before completing its response")),
        }
    }
}

enum Block {
    Text,
    Tool {
        call: ToolCall,
        initial_input: Value,
        streamed_input: bool,
    },
    Other,
}

#[derive(Default)]
struct AnthropicStream {
    cache_refresh: bool,
    blocks: BTreeMap<usize, (Block, bool)>,
    started: bool,
    stopped: bool,
    finish: Option<String>,
    content_bytes: usize,
    tool_count: usize,
    usage: Option<crate::usage::Usage>,
}

impl AnthropicStream {
    fn accept(&mut self, data: &str, emit: &mut impl FnMut(&str) -> Result<()>) -> Result<bool> {
        let value: Value =
            serde_json::from_str(data).map_err(|_| anyhow!("Invalid Anthropic stream event"))?;
        let kind = value["type"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing Anthropic event type"))?;
        match kind {
            "error" => return Err(provider_error(&value)),
            "ping" => {}
            "message_start" => {
                ensure!(!self.started, "Anthropic started the same message twice");
                ensure!(
                    value["message"]["role"] == "assistant",
                    "Invalid Anthropic message role"
                );
                self.started = true;
                if let Some(usage) = value["message"].get("usage") {
                    self.usage.get_or_insert_default().update_anthropic(usage);
                }
            }
            "content_block_start" => {
                ensure!(
                    self.started && self.finish.is_none(),
                    "Unexpected Anthropic content block"
                );
                let index = block_index(&value)?;
                ensure!(
                    self.blocks.len() < 256 && !self.blocks.contains_key(&index),
                    "Invalid Anthropic content block index"
                );
                let content = &value["content_block"];
                let block = match content["type"].as_str() {
                    Some("text") => {
                        emit_text(
                            &mut self.content_bytes,
                            content["text"].as_str().unwrap_or(""),
                            emit,
                        )?;
                        Block::Text
                    }
                    Some("tool_use") => {
                        self.tool_count += 1;
                        ensure!(
                            self.tool_count <= MAX_TOOL_CALLS,
                            "Too many tool calls in one response"
                        );
                        let call = ToolCall {
                            id: content["id"].as_str().unwrap_or("").to_owned(),
                            name: content["name"].as_str().unwrap_or("").to_owned(),
                            arguments: String::new(),
                        };
                        check_call_size(&call)?;
                        let initial_input =
                            content.get("input").cloned().unwrap_or_else(|| json!({}));
                        ensure!(
                            initial_input.is_object(),
                            "Anthropic tool input must be an object"
                        );
                        Block::Tool {
                            call,
                            initial_input,
                            streamed_input: false,
                        }
                    }
                    _ => Block::Other,
                };
                self.blocks.insert(index, (block, false));
            }
            "content_block_delta" => {
                let index = block_index(&value)?;
                let (block, closed) = self
                    .blocks
                    .get_mut(&index)
                    .ok_or_else(|| anyhow!("Anthropic sent a delta without a content block"))?;
                ensure!(
                    !*closed,
                    "Anthropic sent a delta after closing a content block"
                );
                let delta = &value["delta"];
                match delta["type"].as_str() {
                    Some("text_delta") => {
                        ensure!(
                            matches!(block, Block::Text),
                            "Anthropic text delta does not match its content block"
                        );
                        let text = delta["text"]
                            .as_str()
                            .ok_or_else(|| anyhow!("Invalid Anthropic text delta"))?;
                        emit_text(&mut self.content_bytes, text, emit)?;
                    }
                    Some("input_json_delta") => {
                        let Block::Tool {
                            call,
                            streamed_input,
                            ..
                        } = block
                        else {
                            bail!("Anthropic input delta does not match its tool block");
                        };
                        let partial = delta["partial_json"]
                            .as_str()
                            .ok_or_else(|| anyhow!("Invalid Anthropic tool input delta"))?;
                        *streamed_input = true;
                        call.arguments.push_str(partial);
                        check_call_size(call)?;
                    }
                    _ => {} // Thinking/signature and future deltas are not user-facing text.
                }
            }
            "content_block_stop" => {
                let index = block_index(&value)?;
                let (_, closed) = self
                    .blocks
                    .get_mut(&index)
                    .ok_or_else(|| anyhow!("Anthropic closed an unknown content block"))?;
                ensure!(!*closed, "Anthropic closed the same content block twice");
                *closed = true;
            }
            "message_delta" => {
                ensure!(
                    self.started,
                    "Anthropic sent a message delta without a message"
                );
                if let Some(reason) = value["delta"]["stop_reason"].as_str() {
                    ensure!(
                        self.finish.is_none(),
                        "Anthropic sent multiple stop reasons"
                    );
                    self.finish = Some(reason.to_owned());
                }
                if let Some(usage) = value.get("usage") {
                    self.usage.get_or_insert_default().update_anthropic(usage);
                }
            }
            "message_stop" => {
                ensure!(
                    self.started,
                    "Anthropic stopped a message that was not started"
                );
                self.stopped = true;
                return Ok(true);
            }
            _ => {} // Anthropic's versioning contract permits new SSE event types.
        }
        Ok(false)
    }

    fn finish(self) -> Result<Vec<ToolCall>> {
        if !self.stopped {
            return Err(transient("Anthropic disconnected before completing its response"));
        }
        ensure!(
            self.blocks.values().all(|(_, closed)| *closed),
            "Anthropic disconnected before closing its content blocks"
        );
        match self.finish.as_deref() {
            Some("end_turn" | "stop_sequence" | "refusal")
                if self.tool_count == 0 && self.content_bytes > 0 =>
            {
                Ok(Vec::new())
            }
            Some("tool_use") if self.tool_count > 0 => {
                let mut calls = Vec::with_capacity(self.tool_count);
                for (block, _) in self.blocks.into_values() {
                    if let Block::Tool {
                        mut call,
                        initial_input,
                        streamed_input,
                    } = block
                    {
                        if !streamed_input {
                            call.arguments = initial_input.to_string();
                        }
                        calls.push(call);
                    }
                }
                valid_calls(calls)
            }
            Some("max_tokens") if self.cache_refresh => Ok(Vec::new()),
            Some("max_tokens") => {
                bail!("Anthropic reached its output token limit; the response is incomplete")
            }
            Some("refusal") => bail!("Anthropic declined this request"),
            Some("model_context_window_exceeded") => {
                Err(ProviderFailure::new(FailureKind::Overflow, "Anthropic reached the model context window limit").into())
            }
            Some(reason) => bail!(
                "Anthropic ended with {} before returning a usable answer",
                safe_label(reason)
            ),
            None => bail!("Anthropic returned no stop reason"),
        }
    }
}

fn empty_call() -> ToolCall {
    ToolCall {
        id: String::new(),
        name: String::new(),
        arguments: String::new(),
    }
}

fn check_call_size(call: &ToolCall) -> Result<()> {
    ensure!(
        call.id.len() <= 1024
            && call.name.len() <= 256
            && call.arguments.len() <= MAX_ARGUMENT_BYTES,
        "Tool request exceeded the maximum size"
    );
    Ok(())
}

fn valid_calls(mut calls: Vec<ToolCall>) -> Result<Vec<ToolCall>> {
    let mut ids = HashSet::new();
    for call in &mut calls {
        check_call_size(call)?;
        ensure!(
            !call.id.is_empty() && !call.name.is_empty() && ids.insert(call.id.clone()),
            "Provider returned invalid tool-call IDs or names"
        );
        // Several local OpenAI-compatible servers omit an empty argument body.
        if call.arguments.trim().is_empty() {
            call.arguments = "{}".into();
        }
        let arguments: Value = serde_json::from_str(&call.arguments)
            .map_err(|_| anyhow!("Provider returned invalid JSON tool arguments"))?;
        ensure!(
            arguments.is_object(),
            "Provider tool arguments must be a JSON object"
        );
    }
    Ok(calls)
}

fn block_index(value: &Value) -> Result<usize> {
    value["index"]
        .as_u64()
        .filter(|index| *index < 256)
        .map(|index| index as usize)
        .ok_or_else(|| anyhow!("Invalid Anthropic content block index"))
}

fn emit_text(
    bytes: &mut usize,
    text: &str,
    emit: &mut impl FnMut(&str) -> Result<()>,
) -> Result<()> {
    *bytes += text.len();
    ensure!(*bytes <= MAX_REPLY_BYTES, "Reply exceeded the maximum size");
    if !text.is_empty() {
        emit(text)?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FailureKind {
    Authentication,
    RateLimit,
    Quota,
    Transient,
    Rejection,
    ModelNotFound,
    UnsupportedInput,
    Overflow,
    /// Compact this request without lowering the learned token window.
    BodyTooLarge,
    Permanent,
}

#[derive(Debug)]
struct ProviderFailure {
    message: String,
    kind: FailureKind,
    status: Option<reqwest::StatusCode>,
    retry_until: Option<Instant>,
    cooldown_route: Option<[u8; 32]>,
    plan_limit: Option<crate::accounts::plan_allowance::TurnLimit>,
    committed: bool,
    /// What the provider reported for the reply it did not finish.
    usage: Option<crate::usage::Usage>,
}

/// Notify the active chat before fallback can hide the refusal.
pub(crate) fn report_plan_limit(error: Option<&anyhow::Error>, events: &async_channel::Sender<crate::Event>) {
    if let Some(limit) = error.and_then(|e| e.downcast_ref::<ProviderFailure>()).and_then(|e| e.plan_limit.as_ref()) {
        let _ = events.try_send(crate::Event::PlanLimit(limit.clone()));
    }
}

/// Tokens reported with a reply that ended in this error.
fn failed_usage(error: &anyhow::Error) -> Option<crate::usage::Usage> {
    error.downcast_ref::<ProviderFailure>()?.usage
}

impl ProviderFailure {
    fn new(kind: FailureKind, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind,
            status: None,
            retry_until: None,
            cooldown_route: None,
            plan_limit: None,
            committed: false,
            usage: None,
        }
    }
}

impl std::fmt::Display for ProviderFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for ProviderFailure {}

pub(crate) fn is_persistent_model(model: &str) -> bool {
    responses_reasoning::persistent_model(model)
}

pub(crate) fn messages_have_pdf(messages: &[Value]) -> bool {
    messages.iter().any(|message| message["tool_media"]["parts"].as_array().is_some_and(|parts|
        parts.iter().any(|part| part["mime"] == "application/pdf")))
}

pub(crate) fn can_fallback(error: &anyhow::Error) -> bool {
    // A catalog failure is a discovery result, not a failed inference attempt. Its 401 maps to
    // a provider failure for display, but switching inference models cannot fix discovery.
    error.downcast_ref::<crate::models::CatalogFailure>().is_none()
        && error.downcast_ref::<ProviderFailure>().is_some_and(|failure| !failure.committed &&
            matches!(failure.kind, FailureKind::Authentication | FailureKind::RateLimit | FailureKind::Quota | FailureKind::Transient | FailureKind::ModelNotFound | FailureKind::UnsupportedInput))
}

pub(crate) fn retry_until(error: &anyhow::Error) -> Option<Instant> {
    error.downcast_ref::<ProviderFailure>()?.retry_until
}

pub(crate) fn failed_status(error: &anyhow::Error) -> Option<reqwest::StatusCode> {
    error.downcast_ref::<ProviderFailure>()?.status
}

pub(crate) fn failed_cooldown_identity(error: &anyhow::Error) -> Option<[u8; 32]> {
    error.downcast_ref::<ProviderFailure>()?.cooldown_route
}

pub(crate) fn is_overflow(error: &anyhow::Error) -> Option<bool> {
    error.downcast_ref::<ProviderFailure>().map(|failure| {
        matches!(failure.kind, FailureKind::Overflow | FailureKind::BodyTooLarge) && !failure.committed
    })
}

/// Whether the refusal named a byte cap on an uncommitted request, so the request can be
/// replayed and the route's learned token window is still right.
pub(crate) fn is_byte_cap(error: &anyhow::Error) -> Option<bool> {
    error.downcast_ref::<ProviderFailure>().map(|failure| failure.kind == FailureKind::BodyTooLarge && !failure.committed)
}

/// The HTTP status of a provider refusal, when the response carried one.
pub(crate) fn error_status(error: &anyhow::Error) -> Option<u16> {
    error.downcast_ref::<ProviderFailure>()?.status.map(|status| status.as_u16())
}

/// An error a provider sent inside its stream. `event` is the whole event: the error is its
/// `error` member when it has one, and the event itself otherwise. Fields beside `error` still
/// count, because some proxies put the only usable code there.
pub(super) fn provider_error(event: &Value) -> anyhow::Error {
    let error = event.get("error").filter(|error| !error.is_null()).unwrap_or(event);
    let parts = [error, event];
    let named = parts.iter().find_map(|part| {
        part.get("message").and_then(Value::as_str).or_else(|| part["detail"].as_str()).or_else(|| part.as_str())
    });
    let message = named.unwrap_or("Unknown provider error");
    let status = parts.iter()
        .flat_map(|part| ["status", "status_code", "code"].map(|field| &part[field]))
        .find_map(|field| field.as_u64().or_else(|| field.as_str()?.parse().ok()))
        .and_then(|code| reqwest::StatusCode::from_u16(u16::try_from(code).ok()?).ok());
    let kind = classify_failure(status, event, message, true);
    let detail = upstream_detail(Some(event), named).unwrap_or_else(|| message.to_owned());
    let mut failure = ProviderFailure::new(kind, format!("Provider stream error — {detail}"));
    failure.status = status;
    failure.set_retry_after(retry::Hints::default().with_body(event));
    failure.into()
}

fn classify_failure(status: Option<reqwest::StatusCode>, value: &Value, message: &str, authenticated: bool) -> FailureKind {
    use FailureKind::*;
    let status = status.map(|status| status.as_u16());
    let has_code = |codes: &[&str]| {
        [value, &value["error"]].into_iter()
            .flat_map(|part| [part.as_str(), part["code"].as_str(), part["type"].as_str(), part["status"].as_str()])
            .flatten()
            .any(|code| codes.iter().any(|known| code.eq_ignore_ascii_case(known)))
    };
    if status == Some(401) { return Authentication; }
    // Command Code/OpenAI-style quota and entitlement codes.
    if status == Some(402) || has_code(&[
        "insufficient_quota", "usage_limit_reached", "quota_exceeded", "billing_hard_limit_reached",
        "payment_required", "insufficient_credits", "upgrade_required",
        // An account out of credit is reported with 403 and a generic `api_error` type by some proxies.
        "insufficient_balance", "insufficient_funds", "insufficient_user_quota",
    ]) {
        return Quota;
    }
    if status == Some(429) || has_code(&[
        "rate_limit_error", "rate_limit_exceeded", "too_many_requests", "resource_exhausted", "throttled",
    ]) {
        return RateLimit;
    }
    let normalized = message.to_ascii_lowercase();
    if authenticated && matches!(status, None | Some(400 | 403))
        && (has_code(&["authentication_error", "invalid_token", "invalid_api_key", "expired_token", "token_expired",
            "invalid_access_token", "expired_access_token", "token_revoked"])
            || ["invalid_token", "invalid token", "expired token", "token has expired", "invalid api key",
                "invalid access token", "access token expired"].iter().any(|text| normalized.contains(text))) {
        return Authentication;
    }
    if has_code(&["unsupported_parameter", "unknown_parameter"]) {
        return Rejection;
    }
    // Authentication takes precedence when a rejected key and missing model
    // share an error. Otherwise a missing model can move to another route.
    if matches!(status, None | Some(400 | 404))
        && (has_code(&["model_not_found"]) || missing_model::names_missing_model(&normalized)) {
        return ModelNotFound;
    }
    let size_code = has_code(&["request_too_large", "payload_too_large", "content_too_large"]);
    if let Some(kind) = limits::classify(status, message, size_code) {
        return kind;
    }
    if has_code(&["context_length_exceeded", "context_window_exceeded", "model_context_window_exceeded", "prompt_too_long", "max_tokens_exceeded"])
        || crate::context::is_overflow(&anyhow!("{message}"))
    {
        return Overflow;
    }
    // A proxy that re-wraps the body cap without a status leaves nothing else to recognize it,
    // and compaction is the only recovery that changes what is sent.
    if status.is_none() && limits::byte_cap(message) {
        return BodyTooLarge;
    }
    if has_code(&[
        "invalid_request_error", "permission_error", "not_found_error",
        // Command Code routing/refusal codes: the endpoint or model cannot serve this request.
        "unsupported_model", "model_region_unavailable", "content_policy_refused", "upstream_refused",
        "cmd_zdr_no_providers",
    ]) {
        return Rejection;
    }
    if matches!(status, Some(408 | 500..=599))
        || has_code(&[
            "overloaded_error", "server_error", "internal_server_error", "service_unavailable",
            "model_temporarily_unavailable", "upstream_unavailable", "api_error",
        ]) {
        return Transient;
    }
    if matches!(status, Some(400..=499)) {
        return Rejection;
    }
    Permanent
}

fn configured_ssl_cert_file() -> Option<PathBuf> {
    let raw = std::env::var_os("SSL_CERT_FILE")?;
    if raw.to_string_lossy().trim().is_empty() {
        return None;
    }
    Some(PathBuf::from(raw))
}

fn apply_ca_bundle(
    mut builder: reqwest::ClientBuilder,
    bundle: Option<&Path>,
) -> Result<reqwest::ClientBuilder> {
    let Some(path) = bundle else {
        return Ok(builder);
    };
    let pem = std::fs::read(path)
        .with_context(|| format!("Could not read SSL_CERT_FILE '{}'", path.display()))?;
    let certs = reqwest::Certificate::from_pem_bundle(&pem).with_context(|| {
        format!(
            "Invalid PEM certificate bundle in SSL_CERT_FILE '{}'",
            path.display()
        )
    })?;
    ensure!(
        !certs.is_empty(),
        "SSL_CERT_FILE '{}' contains no valid PEM certificates",
        path.display()
    );
    for cert in certs {
        builder = builder.add_root_certificate(cert);
    }
    Ok(builder)
}

fn transient(message: &'static str) -> anyhow::Error {
    ProviderFailure::new(FailureKind::Transient, message).into()
}

pub(crate) fn digest(fields: &[&str]) -> [u8; 32] {
    let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
    for field in fields {
        digest.update(&(field.len() as u64).to_le_bytes());
        digest.update(field.as_bytes());
    }
    digest.finish().as_ref().try_into().expect("SHA-256 digest")
}

pub(crate) fn new_grant_identity() -> String {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut nonce = [0; 16];
    SystemRandom::new().fill(&mut nonce).expect("system RNG");
    hex(&nonce)
}

pub(crate) fn grant_identity(saved: Option<&str>, access: &str, refresh: Option<&str>) -> String {
    saved.map(str::to_owned).unwrap_or_else(|| hex(&digest(&[access, refresh.unwrap_or_default()])))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn safe_label(value: &str) -> String {
    value
        .chars()
        .filter(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '-'))
        .take(64)
        .collect()
}

/// OpenCode Go accepts bare model slugs. Catalog entries are already bare; a user
/// may paste a prefixed ID from another client.
pub(crate) fn opencode_go_model_id(model: &str) -> &str {
    let model = model.trim();
    model
        .strip_prefix("opencode-go/")
        .or_else(|| model.strip_prefix("opencode/"))
        .unwrap_or(model)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OpenCodeGoFamily {
    Kimi,
    DeepSeek,
    Other,
}

fn opencode_go_family(model: &str) -> OpenCodeGoFamily {
    let model = model.trim().to_ascii_lowercase();
    if model.starts_with("kimi") {
        OpenCodeGoFamily::Kimi
    } else if model.starts_with("deepseek") {
        OpenCodeGoFamily::DeepSeek
    } else {
        OpenCodeGoFamily::Other
    }
}

fn opencode_go_effort(effort: &str) -> &str {
    if effort == "ultra" { "max" } else { effort }
}

/// Prefer an effort the catalog lists. Without a listing, keep the requested value.
fn opencode_go_clamp_effort<'a>(effort: &'a str, efforts: &'a [String]) -> &'a str {
    const ORDER: [&str; 8] = ["none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"];
    let effort = opencode_go_effort(effort);
    if efforts.is_empty() {
        return effort;
    }
    if efforts.iter().any(|candidate| candidate == effort) {
        return effort;
    }
    let rank = ORDER.iter().position(|candidate| *candidate == effort).unwrap_or(3);
    ORDER[..=rank].iter().rev()
        .find(|candidate| efforts.iter().any(|listed| listed == **candidate))
        .copied()
        .or_else(|| efforts.first().map(String::as_str))
        .unwrap_or(effort)
}

/// OpenCode Go Chat Completions takes reasoning effort at the top level. Kimi and
/// DeepSeek reject `thinking` plus `reasoning_effort` together, so the toggle is only
/// used for an explicit off switch or an effort the model does not list.
fn apply_opencode_go_chat_reasoning(
    model: &str,
    body: &mut Value,
    effort: &str,
    efforts: &[String],
) {
    let family = opencode_go_family(model);
    if effort == "none" {
        if matches!(family, OpenCodeGoFamily::Kimi | OpenCodeGoFamily::DeepSeek) {
            body["thinking"] = json!({"type": "disabled"});
        } else {
            body["reasoning_effort"] = json!(opencode_go_clamp_effort(effort, efforts));
        }
        return;
    }
    let effort = opencode_go_effort(effort);
    if matches!(family, OpenCodeGoFamily::Kimi | OpenCodeGoFamily::DeepSeek) {
        if efforts.is_empty() || efforts.iter().any(|listed| listed == effort) {
            body["reasoning_effort"] = json!(effort);
        } else {
            // No supported top-level effort: the binary toggle is the only
            // control left, and sending both is rejected.
            body["thinking"] = json!({"type": "enabled"});
        }
        return;
    }
    body["reasoning_effort"] = json!(opencode_go_clamp_effort(effort, efforts));
}

fn apply_opencode_go_anthropic_reasoning(body: &mut Value, effort: &str, efforts: &[String]) {
    let effort = opencode_go_clamp_effort(effort, efforts);
    if effort == "none" {
        body["thinking"] = json!({"type": "disabled"});
        return;
    }
    let budget = match effort {
        "minimal" | "low" => 1_024,
        "medium" => 4_096,
        "high" => 10_240,
        _ => 24_576,
    };
    let budget = budget.min(body["max_tokens"].as_u64().unwrap_or(8_192).saturating_sub(1));
    if budget >= 1_024 {
        body["thinking"] = json!({"type": "enabled", "budget_tokens": budget});
        if let Some(body) = body.as_object_mut() {
            body.remove("temperature");
        }
    }
}

/// The catalog id for a native protocol, matching `GenerationOptions::api_protocol`.
fn commandcode_protocol_id(protocol: Protocol) -> &'static str {
    match protocol {
        Protocol::OpenAi => "chat-completions",
        Protocol::Responses => "responses",
        Protocol::Anthropic => "messages",
    }
}

/// Headless ZDR parity: `MERCURY_COMMANDCODE_ZDR` wins over the CLI's `CMD_ZDR`. Returns
/// `None` when neither is set, so the endpoint default (on) applies.
fn commandcode_zdr_env() -> Option<bool> {
    let parse = |name: &str| match crate::environment::var(name).ok()??.trim() {
        "1" | "true" | "on" => Some(true),
        "0" | "false" | "off" => Some(false),
        _ => None,
    };
    parse("MERCURY_COMMANDCODE_ZDR").or_else(|| parse("CMD_ZDR"))
}

/// Command Code's disable value is `"off"`, not `"none"`. The strongest level is `max`.
fn commandcode_effort(effort: &str) -> &str {
    match effort {
        "none" => "off",
        "ultra" => "max",
        other => other,
    }
}

/// Prefer an effort the catalog lists, but only clamp down; never invent a value. Without an
/// advertised list the requested value is kept (Command Code carries no effort metadata).
fn commandcode_clamp_effort<'a>(effort: &'a str, efforts: &'a [String]) -> &'a str {
    if efforts.is_empty() {
        return effort;
    }
    if efforts.iter().any(|listed| listed == effort) {
        return effort;
    }
    const ORDER: [&str; 8] = ["off", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"];
    let rank = ORDER.iter().position(|candidate| *candidate == effort).unwrap_or(3);
    ORDER[..=rank].iter().rev()
        .find(|candidate| efforts.iter().any(|listed| listed == **candidate))
        .copied()
        .or_else(|| efforts.first().map(String::as_str))
        .unwrap_or(effort)
}

/// Chat Completions takes `reasoning_effort`. A model that cannot disable thinking gets no
/// disable value instead of a value that 400s; Mercury never sends `"none"`.
fn apply_commandcode_chat_reasoning(body: &mut Value, effort: &str, efforts: &[String]) {
    let effort = commandcode_effort(effort);
    if effort == "off" && efforts.is_empty() {
        // Unknown capability: omit rather than risk a 400 from a model that always thinks.
        return;
    }
    body["reasoning_effort"] = json!(commandcode_clamp_effort(effort, efforts));
}

/// Messages follows Anthropic's rules: an effort budget on older models, adaptive thinking with
/// `output_config.effort` when the catalog advertises efforts.
fn apply_commandcode_anthropic_reasoning(body: &mut Value, effort: &str, efforts: &[String]) {
    let effort = commandcode_effort(effort);
    if effort == "off" {
        if efforts.is_empty() {
            // Only disable where the catalog confirms the model lists an off value.
            return;
        }
        body["thinking"] = json!({"type": "disabled"});
        return;
    }
    let effort = commandcode_clamp_effort(effort, efforts);
    if !efforts.is_empty() {
        body["thinking"] = json!({"type": "adaptive"});
        body["output_config"]["effort"] = json!(effort);
        if let Some(body) = body.as_object_mut() {
            body.remove("temperature");
        }
        return;
    }
    let budget = match effort {
        "minimal" | "low" => 1_024,
        "medium" => 4_096,
        "high" => 10_240,
        _ => 24_576,
    };
    let budget = budget.min(body["max_tokens"].as_u64().unwrap_or(8_192).saturating_sub(1));
    if budget >= 1_024 {
        body["thinking"] = json!({"type": "enabled", "budget_tokens": budget});
        if let Some(body) = body.as_object_mut() {
            body.remove("temperature");
        }
    }
}

/// A route-stable `x-opencode-session` for inference that belongs to no conversation
/// (plugin structured calls, embeddings). Conversation turns use `Session`'s ID instead.
fn opencode_go_route_session(config: &Config) -> String {
    let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
    for field in [config.base_url.as_str(), config.model.as_str(), config.api_key.as_str()] {
        digest.update(field.trim().as_bytes());
        digest.update(&[0]);
    }
    let bytes = digest.finish();
    let mut id = String::with_capacity(4 + bytes.as_ref().len() * 2);
    id.push_str("ses_");
    for byte in bytes.as_ref() {
        use std::fmt::Write;
        let _ = write!(id, "{byte:02x}");
    }
    id
}

type Renewal<T> = Pin<Box<dyn Future<Output = Result<T>> + Send>>;
type Recovery = Box<dyn FnOnce(String) -> Renewal<Option<String>> + Send>;
type Renew = Arc<dyn Fn() -> Renewal<RequestCredential> + Send + Sync>;

/// A request's exact credential and, for a locally owned grant, its single recovery action.
pub(crate) struct RequestCredential {
    key: String,
    grant: Option<String>,
    recover: Option<Recovery>,
}

impl RequestCredential {
    pub(crate) fn borrowed(key: String) -> Self {
        Self { key, grant: None, recover: None }
    }

    pub(crate) fn managed(
        key: String,
        grant: String,
        recover: impl FnOnce(String) -> Renewal<Option<String>> + Send + 'static,
    ) -> Self {
        Self { key, grant: Some(grant), recover: Some(Box::new(recover)) }
    }

    /// The sign-in behind this credential. A borrowed one has only its token to go by.
    pub(crate) fn identity(&self) -> String {
        grant_identity(self.grant.as_deref(), &self.key, None)
    }

    async fn recover_rejected(&mut self, failure: &ProviderFailure) -> Result<bool> {
        if failure.kind != FailureKind::Authentication || failure.committed {
            return Ok(false);
        }
        let Some(recover) = self.recover.take() else { return Ok(false) };
        let Some(key) = recover(self.key.clone()).await? else { return Ok(false) };
        if key.is_empty() || key == self.key {
            return Ok(false);
        }
        self.key = key;
        Ok(true)
    }
}

/// Retain the keys used by this provider so later error and fallback redaction covers rotations.
#[derive(Default)]
struct ActiveKeys {
    current: Option<String>,
    grant: Option<String>,
    previous: Vec<String>,
}

#[derive(Clone, Copy)]
enum RequestFormat {
    Json { limit: usize },
    Stream { keep_items: bool, timeout: Option<Duration>, cache_refresh: bool, checkpoint_required: bool },
}

enum ModelResponse {
    Json(Value),
    Stream(ProviderOutput),
}

pub(crate) struct Provider {
    client: Client,
    config: Config,
    compaction: checkpoints::Policy,
    protocol: Protocol,
    endpoint: Url,
    options: crate::models::GenerationOptions,
    /// A managed sign-in is renewed before every model request: a turn can outlast its token
    /// while tools run or an approval waits.
    renew: Option<Renew>,
    keys: Mutex<ActiveKeys>,
    /// The chat's settings before a managed sign-in filled in its token, for work started from
    /// this turn (a delegated child) to renew the sign-in itself.
    unresolved: Option<Config>,
    cliproxyapi_route: crate::models::ModelRoute,
    fallback_credentials: Option<Vec<String>>,
    fallback_lacks_pdf: bool,
    pub(crate) pool_member: Option<crate::fallback::Member>,
    clock: Clock,
}

type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

#[cfg_attr(test, mutants::skip)]
fn system_clock() -> i64 {
    chrono::Utc::now().timestamp()
}

#[cfg(test)]
pub(crate) fn test_clock(now: Arc<std::sync::atomic::AtomicI64>) -> Clock {
    Arc::new(move || now.load(std::sync::atomic::Ordering::SeqCst))
}

fn skips_provider_resolution(kind: ProviderKind) -> bool {
    !kind.is_auto()
}

impl Provider {
    #[cfg(test)]
    pub fn new(config: Config) -> Result<Self> {
        Self::new_with_options(config,crate::models::GenerationOptions::default())
    }

    pub(crate) async fn resolve_config(config: Config) -> Result<Config> {
        if skips_provider_resolution(config.kind) {
            return Ok(config);
        }
        let config = crate::portal::resolve(config).await?;
        crate::accounts::resolve(config).await
    }

    pub fn new_with_options(config: Config, options: crate::models::GenerationOptions) -> Result<Self> {
        Self::build(config, options, true)
    }

    pub(crate) fn for_catalog(config: Config) -> Result<Self> {
        Self::build(config, crate::models::GenerationOptions::default(), false)
    }

    fn build(config: Config, mut options: crate::models::GenerationOptions, inference: bool) -> Result<Self> {
        config.validate()?;
        let mut config = config;
        if config.kind.is_opencode_go() {
            config.model = opencode_go_model_id(&config.model).to_owned();
            ensure!(!config.model.is_empty(), "Enter a model ID");
            if options.session_id.trim().is_empty() {
                options.session_id = opencode_go_route_session(&config);
            }
        }
        if config.kind.is_commandcode() && inference {
            // Discovery works without a key; inference does not.
            ensure!(
                !config.api_key.trim().is_empty(),
                "Enter your Command Code API key in Provider settings"
            );
            if let Some(zdr) = config.commandcode_env_zdr {
                options.zdr = zdr;
            }
        }
        let group = options.provider_group.as_deref();
        let route_key = if inference {
            if config.kind == ProviderKind::CliProxyApi && options.reasoning_effort.is_none() {
                options.reasoning_effort = config.cliproxyapi.as_deref()
                    .and_then(|settings| settings.imported.as_ref())
                    .and_then(|profile| profile.reasoning_effort.clone());
            }
            config.inference_billing_key(group)?.map(str::to_owned)
        } else {
            None
        };
        options.validate()?;
        let (protocol, endpoint) = if config.kind.is_opencode_go() {
            config.opencode_go_native_endpoint(
                options.api_protocol.as_deref(),
                options.api_base_url.as_deref(),
            )?
        } else if config.kind.is_commandcode() {
            config.commandcode_native_endpoint(options.api_protocol.as_deref())?
        } else {
            config.endpoint_for_group(group, inference)?
        };
        let model = config.model.strip_prefix("openai/").unwrap_or(&config.model);
        if protocol == Protocol::OpenAi && matches!(model.split('-').next(), Some("o1" | "o3" | "o4")) {
            options.max_completion_tokens = true;
        }
        let builder = Client::builder()
            .connect_timeout(Duration::from_secs(15))
            // Silence, not length: a long reply may stream for many minutes.
            .read_timeout(Duration::from_secs(180))
            .user_agent(if config.kind.uses_catalog_route() {
                concat!("Mercury/", env!("CARGO_PKG_VERSION"))
            } else {
                concat!("Mercury/", env!("CARGO_PKG_VERSION"))
            })
            .redirect(reqwest::redirect::Policy::none());
        let ca_bundle = (endpoint.scheme() == "https")
            .then(configured_ssl_cert_file)
            .flatten();
        let builder = apply_ca_bundle(builder, ca_bundle.as_deref())?;
        let builder = if config.kind == ProviderKind::CliProxyApi {
            cliproxyapi::direct_client(builder, &config.base_url, &endpoint)?
        } else {
            dialing::apply(builder, &endpoint)
        };
        let client = builder.build().map_err(|error| {
            if let Some(path) = ca_bundle.as_deref() {
                anyhow!(
                    "Could not initialize the model provider connection with SSL_CERT_FILE '{}': {error}",
                    path.display()
                )
            } else {
                anyhow!("Could not initialize the model provider connection")
            }
        })?;
        Ok(Self {
            client,
            config,
            compaction: Default::default(),
            protocol,
            endpoint,
            options,
            renew: None,
            keys: Mutex::new(ActiveKeys { current: route_key, ..ActiveKeys::default() }),
            unresolved: None,
            cliproxyapi_route: Default::default(),
            fallback_credentials: None,
            fallback_lacks_pdf: false,
            pool_member: None,
            clock: Arc::new(system_clock),
        })
    }

    /// Resolve the transport once for a selected model, before sending inference.
    pub(crate) async fn with_model_route(mut self) -> Result<Self> {
        if self.config.kind.is_opencode_go() {
            // The catalog's `limit.output` is the model's real cap. Clamp an explicit user
            // setting here as well as in the desktop so remote and plugin callers cannot
            // send an over-limit value upstream.
            if self.options.max_output_tokens.is_some()
                && let Some(limit) = crate::models::opencode_go_output_limit(&self.config).await
                && let Ok(limit) = u32::try_from(limit)
                && limit > 0
                && let Some(max) = &mut self.options.max_output_tokens
            {
                *max = (*max).min(limit);
            }
            return Ok(self);
        }
        if self.config.kind != ProviderKind::CliProxyApi {
            return Ok(self);
        }
        let mut route = crate::models::resolve_cliproxyapi_route(&self).await?;
        if let Some(wire) = self.config.cliproxyapi.as_deref()
            .and_then(|settings| settings.selected_route(&self.config.model, self.options.provider_group.as_deref()))
            .and_then(|selection| selection.wire)
        {
            route.wire = wire;
        }
        self.set_protocol(route.wire.into())?;
        if let Some(max) = &mut self.options.max_output_tokens
            && let Some(limit) = route.max_output_tokens.and_then(|limit| u32::try_from(limit).ok())
            && limit > 0
        {
            *max = (*max).min(limit);
        }
        self.cliproxyapi_route = route;
        Ok(self)
    }

    pub(crate) fn override_wire(mut self, wire: Option<cliproxyapi::Wire>) -> Result<Self> {
        if let Some(wire) = wire {
            ensure!(!self.config.kind.is_plugin(), "Cannot override model provider protocol");
            self.set_protocol(wire.into())?;
        }
        Ok(self)
    }

    fn set_protocol(&mut self, protocol: Protocol) -> Result<()> {
        let base = self.endpoint.path().strip_suffix(self.protocol.path())
            .ok_or_else(|| anyhow!("Invalid CLIProxyAPI inference endpoint"))?;
        self.endpoint.set_path(&format!("{base}{}", protocol.path()));
        self.protocol = protocol;
        Ok(())
    }

    pub(crate) fn route_identity(&self) -> [u8; 32] {
        self.identity_for(&self.endpoint, &self.key())
    }

    /// Only an actual model response can report a limit. A local cooldown may instead
    /// have come from a temporary outage with Retry-After.
    fn plan_limit(&self, kind: FailureKind, credential: &RequestCredential) -> Option<crate::accounts::plan_allowance::TurnLimit> {
        if !matches!(kind, FailureKind::RateLimit | FailureKind::Quota) {
            return None;
        }
        crate::accounts::turn_limit(self.unresolved.as_ref()?, credential)
    }

    pub(crate) fn cooldown_identity(&self) -> [u8; 32] {
        let keys = self.keys.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = keys.current.as_deref().unwrap_or(&self.config.api_key);
        self.cooldown_identity_for(&self.endpoint, key, keys.grant.as_deref())
    }

    fn cooldown_identity_for(&self, endpoint: &Url, key: &str, grant: Option<&str>) -> [u8; 32] {
        match grant {
            Some(grant) => digest(&[
                endpoint.as_str(), self.protocol.path(), self.config.model.trim(),
                self.options.provider_group.as_deref().unwrap_or_default(), "managed-grant", grant,
            ]),
            None => self.identity_for(endpoint, key),
        }
    }

    fn identity_for(&self, endpoint: &Url, key: &str) -> [u8; 32] {
        digest(&[
            endpoint.as_str(), self.protocol.path(), self.config.model.trim(),
            self.options.provider_group.as_deref().unwrap_or_default(), key.trim(),
        ])
    }

    pub(crate) fn with_fallback_pdf(mut self, supported: Option<bool>) -> Self {
        self.fallback_lacks_pdf = supported != Some(true);
        self
    }

    pub(crate) fn with_pool_member(mut self, member: crate::fallback::Member) -> Self {
        self.pool_member = Some(member);
        self
    }

    pub(crate) fn is_fallback(&self) -> bool {
        self.fallback_credentials.is_some()
    }

    pub(crate) fn protect_fallback(mut self, credentials: Vec<String>) -> Self {
        self.fallback_credentials = Some(credentials);
        self
    }

    pub(crate) fn failed_credentials(&self) -> Vec<String> {
        let mut credentials = self.fallback_credentials.clone().unwrap_or_default();
        credentials.extend(self.config.credential_values().map(str::to_owned));
        let keys = self.keys.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        credentials.extend(keys.previous.iter().chain(keys.current.iter()).map(|key| key.trim().to_owned()));
        credentials.retain(|key| !key.is_empty());
        credentials.sort_unstable_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        credentials.dedup();
        credentials
    }

    pub(crate) fn model_context_length(&self) -> Option<usize> {
        self.cliproxyapi_route.context_length.and_then(|length| usize::try_from(length).ok())
            .filter(|length| *length >= 1_024)
    }

    pub(crate) fn client(&self) -> &Client {
        &self.client
    }

    pub(crate) fn endpoint(&self) -> &Url { &self.endpoint }

    pub(crate) fn wire(&self) -> Option<cliproxyapi::Wire> {
        (self.config.kind == ProviderKind::CliProxyApi).then(|| match self.protocol {
            Protocol::OpenAi => cliproxyapi::Wire::ChatCompletions,
            Protocol::Anthropic => cliproxyapi::Wire::AnthropicMessages,
            Protocol::Responses => cliproxyapi::Wire::CodexResponses,
        })
    }

    /// Renew the token for `original`'s managed sign-in (an account or Nous Portal chosen with no
    /// key of its own) before each model request.
    pub(crate) fn renewing(self, original: &Config) -> Self {
        if original.kind == ProviderKind::CliProxyApi || !original.api_key.trim().is_empty() {
            return self;
        }
        let (renew, grant): (Option<Renew>, Option<String>) = if crate::portal::is_portal(&original.base_url) {
            let base = self.config.base_url.trim_end_matches('/').to_owned();
            let grant = crate::portal::grant_for_token(&base, &self.config.api_key);
            (Some(Arc::new(move || Box::pin(crate::portal::request_credential(base.clone())))), grant)
        } else if let Some(account) = crate::accounts::for_base_url(&original.base_url)
            .filter(|account| self.config.base_url.trim().trim_end_matches('/') == account.base_url) {
            let grant = crate::accounts::grant_for_token(account.id, &self.config.api_key);
            (Some(Arc::new(move || Box::pin(crate::accounts::request_credential(account.id)))), grant)
        } else {
            (None, None)
        };
        let managed = renew.is_some();
        let mut provider = self.with_renewal(renew);
        if managed {
            // Only a saved Codex sign-in can lose a Persistent opt-in to a catalog update.
            // Other routes keep their normal fixed-effort fallback.
            if crate::models::direct_codex(original)
                && responses_reasoning::persistent_model(&provider.config.model)
                && provider.options.reasoning_effort.as_deref() == Some(responses_reasoning::PERSISTENT_EFFORT)
                && !crate::models::offers_persistent(&provider.options.reasoning_efforts)
            {
                provider.options.reasoning_effort = None;
            }
            provider.unresolved = Some(original.clone());
        }
        provider.keys.get_mut().unwrap_or_else(std::sync::PoisonError::into_inner).grant = grant;
        provider
    }

    /// Settings for a new turn started from this one: a managed sign-in is resolved again there,
    /// so it is renewed like this turn's, never frozen at this turn's token.
    pub(crate) fn turn_config(&self) -> Config {
        self.unresolved.clone().unwrap_or_else(|| self.config.clone())
    }

    fn with_renewal(mut self, renew: Option<Renew>) -> Self {
        self.renew = renew;
        self
    }

    fn key(&self) -> String {
        self.keys.lock().unwrap_or_else(std::sync::PoisonError::into_inner).current.clone()
            .unwrap_or_else(|| self.config.api_key.clone())
    }

    fn record_credential(&self, credential: &RequestCredential) {
        let mut keys = self.keys.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        keys.grant.clone_from(&credential.grant);
        let key = &credential.key;
        if keys.current.as_deref() == Some(key) { return; }
        if let Some(prior) = keys.current.replace(key.to_owned())
            && !keys.previous.contains(&prior) {
            keys.previous.push(prior);
        }
    }

    pub(crate) fn continuation_route(&self) -> Option<String> {
        matches!(self.protocol, Protocol::OpenAi | Protocol::Responses)
            .then(|| hex(&self.route_identity()))
    }

    pub(crate) fn config(&self) -> &Config { &self.config }

    pub(crate) fn protocol_kind(&self) -> Protocol { self.protocol }

    #[allow(dead_code)]
    pub(crate) fn classify(&self) -> crate::fallback::RouteClassification {
        crate::fallback::classify_route(self)
    }

    fn keeps_response_reasoning(&self) -> bool {
        self.protocol == Protocol::Responses
            && (self.config.kind == ProviderKind::CliProxyApi || self.config.kind.is_commandcode())
    }

    pub(crate) fn persistent_turn(&self, tools: &[Value]) -> bool {
        self.protocol == Protocol::Responses
            && self.config.kind == ProviderKind::Auto
            && !tools.is_empty()
            && self.options.reasoning_effort.as_deref() == Some(responses_reasoning::PERSISTENT_EFFORT)
            && self.unresolved.as_ref().is_some_and(crate::models::direct_codex)
            && responses_reasoning::persistent_model(&self.config.model)
    }

    #[cfg(test)]
    pub(crate) fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    pub(crate) fn options(&self) -> &crate::models::GenerationOptions { &self.options }

    fn error_message(&self, raw: &str) -> String {
        let mut text = raw.to_owned();
        for key in self.failed_credentials() {
            text = text.replace(&key, "[redacted]");
        }
        text.chars()
            .filter(|character| !character.is_control() || *character == '\n')
            .take(480)
            .collect()
    }

    #[cfg(test)]
    pub async fn stream(
        &self,
        messages: Vec<Value>,
        emit: impl FnMut(&str) -> Result<()>,
    ) -> Result<Vec<ToolCall>> {
        self.stream_with_tools(messages, &crate::tools::tool_specs(), emit)
            .await
    }

    /// This future owns the request and response stream. Dropping it (as the
    /// session does when cancelled) stops reading and drops the HTTP I/O.
    #[cfg(test)]
    pub async fn stream_with_tools(
        &self,
        messages: Vec<Value>,
        tools: &[Value],
        emit: impl FnMut(&str) -> Result<()>,
    ) -> Result<Vec<ToolCall>> {
        Ok(self.stream_with_evidence(messages, tools, emit).await?.calls)
    }

    pub(crate) async fn stream_with_evidence(
        &self,
        messages: Vec<Value>,
        tools: &[Value],
        emit: impl FnMut(&str) -> Result<()>,
    ) -> Result<ProviderOutput> {
        self.stream_with_replay(messages, tools, None, false, emit).await
    }

    pub(crate) async fn stream_with_replay(
        &self,
        mut messages: Vec<Value>,
        tools: &[Value],
        replay: Option<&str>,
        checkpoint_required: bool,
        mut emit: impl FnMut(&str) -> Result<()>,
    ) -> Result<ProviderOutput> {
        // A tool can add a document after this fallback answered a text-only round.
        if self.fallback_lacks_pdf && messages_have_pdf(&messages) {
            return Err(ProviderFailure::new(
                FailureKind::UnsupportedInput, "Fallback model does not advertise PDF input",
            ).into());
        }
        if self.fallback_credentials.is_some() {
            let protected = self.failed_credentials();
            let keys = protected.iter().map(String::as_str).collect::<Vec<_>>();
            crate::privacy::redact_known_credentials(&mut messages, &keys);
        }
        if messages.iter().any(crate::attachment::has_audio)
            && let Some(reason) = self.audio_refusal().await
        {
            crate::attachment::omit_audio(&mut messages, reason);
        }
        let mut body = self.stream_body(&messages, tools)?;
        self.prepare_generation(&mut body, tools)?;
        let keep_items = self.protocol == Protocol::Responses;
        if self.keeps_response_reasoning() {
            body["include"] = json!(["reasoning.encrypted_content"]);
        }
        let (mut output, scope) = match self
            .request_stream(&mut body, replay, keep_items, None, checkpoint_required, &mut emit)
            .await
        {
            Ok(pair) => pair,
            Err(error) if self.unsupported_model(&error) => {
                // The saved route can drift: a model may move from one wire to another. Re-resolve
                // once from the catalog and retry on the corrected path. If the route does not
                // change, report the original error rather than retrying blindly.
                let Some(protocol) = self.commandcode_reresolved_protocol().await else {
                    return Err(error);
                };
                let mut retry_options = self.options.clone();
                retry_options.api_protocol = Some(commandcode_protocol_id(protocol).to_owned());
                let retry = Provider::build(self.config.clone(), retry_options, true)?;
                let keep_items = retry.protocol == Protocol::Responses;
                let mut retry_body = retry.stream_body(&messages, tools)?;
                retry.prepare_generation(&mut retry_body, tools)?;
                if retry.keeps_response_reasoning() {
                    retry_body["include"] = json!(["reasoning.encrypted_content"]);
                }
                let (output, scope) = retry
                    .request_stream(&mut retry_body, replay, keep_items, None, checkpoint_required, &mut emit)
                    .await?;
                let mut output = output;
                if keep_items {
                    output.continuation =
                        responses_reasoning::capture(&scope, std::mem::take(&mut output.response_items));
                }
                if retry.protocol == Protocol::OpenAi || keep_items {
                    output.replay_route = Some(scope);
                }
                return Ok(output);
            }
            Err(error) => return Err(error),
        };
        if keep_items {
            output.continuation = responses_reasoning::capture(&scope, std::mem::take(&mut output.response_items));
        }
        if self.protocol == Protocol::OpenAi || keep_items {
            output.replay_route = Some(scope);
        }
        if self.cache_marks().is_some() && self.renew.is_none() && self.fallback_credentials.is_none() {
            output.cache_body = Some(body);
        }
        Ok(output)
    }

    /// Assemble the request body for the provider's selected protocol.
    fn stream_body(&self, messages: &[Value], tools: &[Value]) -> Result<Value> {
        let mut messages = messages.to_vec();
        if self.protocol != Protocol::Responses {
            responses_reasoning::clear_for_other_protocols(&mut messages);
        } else if !self.persistent_turn(tools) {
            responses_reasoning::strip_timing_replay(&mut messages);
        }
        let mut body = match self.protocol {
            Protocol::OpenAi => {
                let mut body =
                    json!({"model":self.config.model.trim(),"messages":crate::tool_media::chat_messages(messages),"stream":true});
                // OpenAI sends usage on a stream only when asked. Some strict endpoints refuse the
                // extension, so it is asked only of the hosts known to accept it.
                if matches!(self.endpoint.host_str(), Some("api.openai.com" | "openrouter.ai")) {
                    body["stream_options"] = json!({"include_usage": true});
                }
                if !tools.is_empty() {
                    body["tools"] = json!(tools);
                }
                body
            }
            Protocol::Anthropic => anthropic_body(self.config.model.trim(), messages, tools)?,
            Protocol::Responses => responses_body_aliased(
                self.config.model.trim(),
                messages,
                tools,
                self.aliases_reserved_tools(),
            ),
        };
        match self.protocol {
            Protocol::Anthropic => cache_anthropic_prefix(&mut body, self.options.cache_tier),
            Protocol::OpenAi => cache_openrouter_prefix(&self.endpoint, &mut body, self.options.cache_tier),
            Protocol::Responses => {}
        }
        Ok(body)
    }

    /// The lifetime this provider's requests ask the cache for, when they carry cache marks.
    pub(crate) fn cache_marks(&self) -> Option<crate::prompt_cache::Tier> {
        let marked = match self.protocol {
            Protocol::Anthropic => true,
            Protocol::OpenAi => openrouter_marks(&self.endpoint, self.config.model.trim()),
            Protocol::Responses => false,
        };
        marked.then_some(self.options.cache_tier)
    }

    /// Whether this error is Command Code's `400 unsupported_model` (or `invalid_request_error`
    /// naming an unsupported model), meaning the saved wire is wrong for the selected model.
    fn unsupported_model(&self, error: &anyhow::Error) -> bool {
        if !self.config.kind.is_commandcode() {
            return false;
        }
        let Some(failure) = error.downcast_ref::<ProviderFailure>() else {
            return false;
        };
        failure.status == Some(reqwest::StatusCode::BAD_REQUEST)
            && matches!(failure.kind, FailureKind::Rejection | FailureKind::ModelNotFound)
    }

    /// Re-read the public catalog for the selected model and derive its native protocol. A `400
    /// unsupported_model` from Command Code means the saved protocol no longer matches; this
    /// resolves the correct wire once so a drifted route does not hard-fail until rediscovery.
    /// Returns `None` when the model is gone or the derived protocol is unchanged.
    async fn commandcode_reresolved_protocol(&self) -> Option<Protocol> {
        let config = self.config.clone();
        let models = tokio::time::timeout(Duration::from_secs(10), crate::models::discover(config))
            .await
            .ok()
            .and_then(Result::ok)?;
        let model = models.into_iter().find(|model| model.id == self.config.model.trim())?;
        let recommended = model.recommended_api.as_deref().or_else(|| model.derived_api())?;
        let protocol = match recommended {
            "responses" => Protocol::Responses,
            "messages" => Protocol::Anthropic,
            _ => Protocol::OpenAi,
        };
        (protocol != self.protocol).then_some(protocol)
    }

    fn prepare_generation(&self, body: &mut Value, tools: &[Value]) -> Result<()> {
        self.apply_generation_options(body)?;
        if self.persistent_turn(tools) {
            responses_reasoning::enable_persistent(body)?;
        }
        Ok(())
    }

    fn prepare_request_wire<'a>(
        &self,
        body: &'a mut Value,
        compact: &'a mut Option<checkpoints::Attempt>,
        replay: Option<&str>,
        scope: &str,
        credential: &RequestCredential,
    ) -> Result<&'a Value> {
        self.revalidate_replay(body, compact, replay, scope, credential)?;
        let wire = compact.as_ref().map_or(&*body, |attempt| &attempt.wire);
        responses_reasoning::check_input_deadline(&wire["input"], (self.clock)())?;
        Ok(wire)
    }

    pub(crate) fn apply_generation_options(&self, body: &mut Value) -> Result<()> {
        if self.config.kind.is_opencode_go() {
            return self.apply_opencode_go_options(body);
        }
        if self.config.kind.is_commandcode() {
            self.assert_zdr_tools(body)?;
            return self.apply_commandcode_options(body);
        }
        if self.config.kind != ProviderKind::CliProxyApi {
            let applied = match self.protocol {
                Protocol::Responses => self.options.apply_responses(body),
                _ => self.options.apply(body, self.protocol == Protocol::Anthropic),
            };
            applied?;
            if self.endpoint.host_str() == Some("openrouter.ai")
                && let Some(routing) = &self.options.openrouter_provider
            {
                body["provider"] = routing.clone();
            }
            return Ok(());
        }
        let mut options = self.options.clone();
        let selected = options.take_fixed_effort();
        match self.protocol {
            Protocol::Responses => options.apply_responses(body)?,
            Protocol::Anthropic | Protocol::OpenAi => options.apply(body, self.protocol == Protocol::Anthropic)?,
        }
        if self.protocol == Protocol::Anthropic && options.max_output_tokens.is_none()
            && let Some(max) = self.cliproxyapi_route.max_output_tokens {
            body["max_tokens"] = json!(max);
        }
        let Some(effort) = selected.as_deref() else { return Ok(()) };
        let effort = self.cliproxyapi_route.clamp_effort(effort);
        match self.protocol {
            Protocol::OpenAi => body["reasoning_effort"] = json!(effort),
            Protocol::Responses => body["reasoning"] = json!({"effort": effort}),
            Protocol::Anthropic if effort == "none" => body["thinking"] = json!({"type": "disabled"}),
            Protocol::Anthropic if !self.cliproxyapi_route.reasoning_efforts.is_empty() => {
                body["thinking"] = json!({"type": "adaptive"});
                body["output_config"]["effort"] = json!(effort);
            }
            Protocol::Anthropic => {
                let budget = match effort {
                    "minimal" | "low" => 1_024,
                    "medium" => 4_096,
                    "high" => 10_240,
                    _ => 24_576,
                };
                let budget = budget.min(body["max_tokens"].as_u64().unwrap_or(0).saturating_sub(1));
                if budget >= 1_024 {
                    body["thinking"] = json!({"type": "enabled", "budget_tokens": budget});
                    body.as_object_mut().expect("request body").remove("temperature");
                }
            }
        }
        Ok(())
    }

    fn apply_opencode_go_options(&self, body: &mut Value) -> Result<()> {
        let mut options = self.options.clone();
        let effort = options.take_fixed_effort();
        match self.protocol {
            Protocol::Responses => {
                options.apply_responses(body)?;
                if let Some(effort) = effort.as_deref() {
                    let effort = opencode_go_clamp_effort(effort, &self.options.reasoning_efforts);
                    body["reasoning"] = json!({"effort": effort});
                }
            }
            Protocol::Anthropic => {
                options.apply(body, true)?;
                if let Some(effort) = effort.as_deref() {
                    apply_opencode_go_anthropic_reasoning(body, effort, &self.options.reasoning_efforts);
                }
            }
            Protocol::OpenAi => {
                options.apply(body, false)?;
                if let Some(effort) = effort.as_deref() {
                    apply_opencode_go_chat_reasoning(&self.config.model, body, effort, &self.options.reasoning_efforts);
                }
            }
        }
        Ok(())
    }

    fn aliases_reserved_tools(&self) -> bool {
        self.config.kind.is_opencode_go() && self.protocol == Protocol::Responses
    }

    /// Command Code rejects `"none"`; the disable value is `"off"`, and only models that can
    /// disable thinking accept it. Per-route translation mirrors the documented controls.
    fn apply_commandcode_options(&self, body: &mut Value) -> Result<()> {
        let mut options = self.options.clone();
        let effort = options.take_fixed_effort();
        match self.protocol {
            Protocol::Responses => {
                options.apply_responses(body)?;
                if let Some(effort) = effort.as_deref() {
                    let effort = commandcode_effort(effort);
                    let mut reasoning = json!({"effort": effort});
                    if effort != "off" {
                        // Keep the chain of thought across tool loops.
                        reasoning["summary"] = json!("auto");
                    }
                    body["reasoning"] = reasoning;
                }
            }
            Protocol::Anthropic => {
                options.apply(body, true)?;
                if let Some(effort) = effort.as_deref() {
                    apply_commandcode_anthropic_reasoning(body, effort, &self.options.reasoning_efforts);
                }
            }
            Protocol::OpenAi => {
                options.apply(body, false)?;
                if let Some(effort) = effort.as_deref() {
                    apply_commandcode_chat_reasoning(body, effort, &self.options.reasoning_efforts);
                }
            }
        }
        Ok(())
    }

    /// Under ZDR only client-executed tools are accepted (`function`, `custom`, `local_shell`).
    /// Mercury only ever sends `function` tools, so this is satisfied by construction; assert it
    /// so a future built-in declaration fails here with a clear message instead of upstream.
    fn assert_zdr_tools(&self, body: &Value) -> Result<()> {
        if !self.options.zdr {
            return Ok(());
        }
        if let Some(tools) = body["tools"].as_array() {
            ensure!(
                tools.iter().all(|tool| tool["type"] == "function"
                    || (self.protocol == Protocol::Anthropic
                        && tool.get("type").is_none()
                        && tool["name"].is_string()
                        && tool["input_schema"].is_object())),
                "Zero Data Retention only accepts client-executed function tools; disable ZDR to use a built-in tool"
            );
        }
        Ok(())
    }

    fn post(&self, endpoint: &Url, body: &Value, accept: &str, key: &str) -> RequestBuilder {
        let mut request = self
            .client
            .post(endpoint.clone())
            .header("accept", accept)
            .json(body);
        if self.config.kind.is_opencode_go() {
            let session = self.options.session_id.trim();
            if !session.is_empty() {
                request = request.header("x-opencode-session", session);
            }
            request = request.header("x-title", "Mercury");
        }
        if is_trustedrouter(endpoint) {
            request = request.header("x-title", "Mercury");
        }
        if self.config.kind.is_commandcode() && self.options.zdr {
            // ZDR is a per-request header, never a body field. Omitting it silently would hand
            // the user the weaker default retention posture.
            request = request.header("x-cmd-zdr", "1");
        }
        self.authenticate(request, endpoint, key)
    }

    pub(crate) fn catalog_url(&self) -> Result<Url> {
        if self.config.kind == ProviderKind::CliProxyApi {
            return Ok(cliproxyapi::url(&cliproxyapi::root(&self.config.base_url)?, "/v1/models"));
        }
        if self.config.kind.is_opencode_go() {
            return self.config.opencode_go_catalog_url();
        }
        if self.config.kind.is_commandcode() {
            return self.config.commandcode_catalog_url();
        }
        let base = self.endpoint.path().strip_suffix(self.protocol.path())
            .ok_or_else(|| anyhow!("Invalid model catalog endpoint"))?;
        let mut endpoint = self.endpoint.clone();
        endpoint.set_path(&format!("{base}/models"));
        Ok(endpoint)
    }

    pub(crate) fn catalog_requests(&self) -> Result<Vec<RequestBuilder>> {
        let endpoint = self.catalog_url()?;
        // The subscription catalog gates models on CLI compatibility, independently of
        // this desktop's release. An empty catalog can try the legacy sentinel.
        let versions: &[Option<&str>] = if self.config.kind.is_auto() && self.protocol == Protocol::Responses {
            &[Some("99.0.0"), Some("0.0.0")]
        } else {
            &[None]
        };
        Ok(versions.iter().map(|version| {
            let mut endpoint = endpoint.clone();
            if let Some(version) = version {
                endpoint.query_pairs_mut().append_pair("client_version", version);
            }
            // TrustedRouter publishes its catalog: ask for the text models and leave the key out.
            let public = is_trustedrouter(&endpoint);
            if public {
                endpoint.query_pairs_mut().append_pair("output_modalities", "text");
            }
            let request = self.client.get(endpoint.clone())
                .header("accept", "application/json")
                .timeout(Duration::from_secs(35));
            if public {
                return request;
            }
            if self.config.kind == ProviderKind::CliProxyApi {
                let key = self.config.api_key.trim();
                if key.is_empty() { request } else { request.bearer_auth(key) }
            } else {
                self.authenticate(request, &endpoint, &self.key())
            }
        }).collect())
    }

    /// `GET {base}/v1/usage`: the rolling, weekly, and monthly Go meters.
    pub(crate) async fn opencode_go_usage(&self) -> Result<crate::models::GoUsage> {
        ensure!(self.config.kind.is_opencode_go(), "OpenCode Go usage is only available for OpenCode Go");
        let endpoint = self.config.opencode_go_usage_url()?;
        let request = self.client.get(endpoint.clone())
            .header("accept", "application/json")
            .timeout(Duration::from_secs(35));
        let key = self.key();
        let response = Self::send_request(
            self.authenticate(request, &endpoint, &key),
            !key.trim().is_empty(),
            self.config.kind,
        ).await?;
        let bytes = response.bytes().await
            .map_err(|_| anyhow!("OpenCode Go usage response was interrupted"))?;
        ensure!(bytes.len() <= 65_536, "OpenCode Go usage response exceeded the maximum size");
        let value: Value = serde_json::from_slice(&bytes)
            .context("OpenCode Go returned an invalid usage response")?;
        crate::models::GoUsage::from_response(&value)
    }

    /// Send one authenticated read. A managed sign-in is renewed once if its token is rejected.
    pub(crate) async fn renewing_request(
        credential: &mut RequestCredential,
        request: impl Fn(&str) -> RequestBuilder,
    ) -> Result<Response> {
        loop {
            let sent = Self::send_request(request(&credential.key), !credential.key.trim().is_empty(), ProviderKind::Auto).await;
            let error = match sent {
                Ok(response) => return Ok(response),
                Err(error) => error,
            };
            let renewed = match error.downcast_ref::<ProviderFailure>() {
                Some(failure) => credential.recover_rejected(failure).await.unwrap_or(false),
                None => false,
            };
            if renewed { continue; }
            return Err(error);
        }
    }

    /// Nous automatic model selection makes an authenticated catalog request before inference.
    pub(crate) async fn portal_catalog_request(
        mut credential: RequestCredential,
        request: impl Fn(&str) -> RequestBuilder,
    ) -> Result<(Response, String)> {
        match Self::renewing_request(&mut credential, request).await {
            Ok(response) => Ok((response, credential.key)),
            Err(error) => match failed_status(&error) {
                Some(status) => bail!("Nous model discovery returned HTTP {status}"),
                None => bail!("Could not reach the Nous model catalog"),
            },
        }
    }

    fn authenticate(&self, mut request: RequestBuilder, endpoint: &Url, key: &str) -> RequestBuilder {
        let key = key.trim();
        if self.config.kind.is_commandcode() {
            // Command Code takes a Bearer token on every route, including Messages. It rejects
            // `x-api-key` even on the Anthropic wire.
            if !key.is_empty() {
                request = request.bearer_auth(key);
            }
            if self.protocol == Protocol::Anthropic {
                request = request.header("anthropic-version", "2023-06-01");
            }
            return request;
        }
        if self.config.kind.is_opencode_go() {
            if !key.is_empty() {
                request = request.bearer_auth(key);
            }
            // The Messages wire reads its version even when auth is bearer.
            if self.protocol == Protocol::Anthropic {
                request = request.header("anthropic-version", "2023-06-01");
            }
            return request;
        }
        match self.protocol {
            Protocol::Anthropic => {
                request = request.header("anthropic-version", "2023-06-01");
                if !key.is_empty() {
                    request = request.header("x-api-key", key);
                    // OAuth gateways (MiniMax) authenticate the bearer token.
                    if self.config.kind == ProviderKind::CliProxyApi || endpoint.path().contains("/anthropic/") {
                        request = request.bearer_auth(key);
                    }
                }
            }
            Protocol::Responses if self.config.kind.is_auto() => {
                request = request.bearer_auth(key).header("originator", "hermes-agent")
                    .header("User-Agent", concat!("HermesAgent/", env!("CARGO_PKG_VERSION")));
                for (name, value) in codex_account_headers(key) { request = request.header(name, value); }
            }
            Protocol::OpenAi | Protocol::Responses => {
                if !key.is_empty() {
                    request = request.bearer_auth(key);
                }
            }
        }
        request
    }

    async fn send_request(request: RequestBuilder, authenticated: bool, kind: ProviderKind) -> Result<Response> {
        let response = request.send().await.map_err(|error| {
            let message = if error.is_timeout() {
                "Model provider connection timed out"
            } else {
                "Could not reach model provider"
            };
            let kind = if !error.is_builder() && (error.is_connect() || error.is_timeout() || error.is_request()) {
                FailureKind::Transient
            } else {
                FailureKind::Permanent
            };
            ProviderFailure::new(kind, message)
        })?;
        if !response.status().is_success() {
            return Err(http_error(response, authenticated, kind).await);
        }
        Ok(response)
    }

    /// A cache replay is a single metered, tool-free maintenance action.
    /// Never automatically retry, emit text, run returned calls or change protocol.
    pub(crate) async fn refresh_cache(&self, body: &mut Value) -> Result<ProviderOutput> {
        ensure!(self.cache_marks().is_some() && body["max_tokens"] == 1, "Invalid cache refresh");
        let format = RequestFormat::Stream {
            keep_items: false, timeout: Some(Duration::from_secs(20)), cache_refresh: true, checkpoint_required: false,
        };
        let (response, _) = self.model_request(&self.endpoint, body, None, format, |_| Ok(())).await?;
        let ModelResponse::Stream(output) = response else { unreachable!("expected model event stream") };
        Ok(output)
    }

    /// One priced text-only pass on the selected API-key route. Never retry,
    /// change protocol, renew a login or dispatch calls from its output.
    pub(crate) async fn prepare_summary(&self, messages: &[Value], limit: u64) -> Result<(String, ProviderOutput)> {
        ensure!(self.can_prepare_summary() && (1..=1024).contains(&limit), "Invalid summary route or limit");
        let mut body = self.stream_body(messages, &[])?;
        let cap = if self.options.max_completion_tokens { "max_completion_tokens" } else { "max_tokens" };
        body[cap] = json!(limit);
        body["stream_options"] = json!({"include_usage":true});
        let format = RequestFormat::Stream {
            keep_items: false, timeout: Some(Duration::from_secs(30)), cache_refresh: true, checkpoint_required: false,
        };
        let mut text = String::new();
        let mut oversized = false;
        let (response, _) = self.model_request(&self.endpoint, &mut body, None, format, |part| {
            if text.len().saturating_add(part.len()) > 8192 {
                oversized = true;
            } else if !oversized {
                text.push_str(part);
            }
            Ok(())
        }).await?;
        let ModelResponse::Stream(output) = response else { unreachable!("expected model event stream") };
        if oversized || output.truncated || output.maintenance_error.is_some() {
            text.clear();
        }
        Ok((text, output))
    }

    pub(crate) fn can_prepare_summary(&self) -> bool {
        self.config.kind == ProviderKind::Auto && !self.config.api_key.trim().is_empty()
            && self.protocol == Protocol::OpenAi && self.options.provider_group.is_none()
            && matches!(self.options.api_protocol.as_deref(), None | Some("chat-completions"))
            && self.options.api_base_url.is_none()
            && self.options.openrouter_provider.is_none()
            && self.fallback_credentials.is_none() && self.renew.is_none()
    }

    pub(crate) fn set_cache_tier(&mut self, tier: crate::prompt_cache::Tier) {
        self.options.cache_tier = tier;
    }

    async fn request_stream(
        &self,
        body: &mut Value,
        replay: Option<&str>,
        keep_items: bool,
        timeout: Option<Duration>,
        checkpoint_required: bool,
        emit: impl FnMut(&str) -> Result<()>,
    ) -> Result<(ProviderOutput, String)> {
        let (response, scope) = self.model_request(
            &self.endpoint, body, replay, RequestFormat::Stream { keep_items, timeout, cache_refresh: false, checkpoint_required }, emit,
        ).await?;
        let ModelResponse::Stream(output) = response else { unreachable!("expected model event stream") };
        Ok((output, scope))
    }

    async fn model_request(
        &self,
        endpoint: &Url,
        body: &mut Value,
        replay: Option<&str>,
        format: RequestFormat,
        mut emit: impl FnMut(&str) -> Result<()>,
    ) -> Result<(ModelResponse, String)> {
        ensure!(
            (endpoint == &self.endpoint || self.embedding_url().is_ok_and(|embed| endpoint == &embed))
                && body["model"].as_str() == Some(self.config.model.trim()),
            "The model request differs from its bound provider route"
        );
        let mut compact = checkpoints::Attempt::prepare(self, body, replay);
        if matches!(format, RequestFormat::Stream { checkpoint_required: true, .. })
            && !compact.as_ref().is_some_and(checkpoints::Attempt::required)
        {
            return Err(RefitRequired::Unavailable.into());
        }
        let mut credential = match &self.renew {
            Some(renew) => renew().await.map_err(|error| ProviderFailure::new(
                FailureKind::Authentication, self.error_message(&format!("{error:#}")),
            ))?,
            None => RequestCredential::borrowed(self.key()),
        };
        let mut transient_retry = false;
        let mut rejected_reasoning = false;
        let (accept, timeout) = match format {
            RequestFormat::Json { .. } => ("application/json", Some(inference::INFERENCE_TIMEOUT)),
            RequestFormat::Stream { timeout, .. } => ("text/event-stream", timeout),
        };
        loop {
            if let Some(member) = &self.pool_member && member.check(&self.config).is_err() {
                return Err(ProviderFailure::new(FailureKind::Authentication, "Pooled credential is no longer active").into());
            }
            self.record_credential(&credential);
            let route = self.identity_for(endpoint, &credential.key);
            let cooldown_route = self.cooldown_identity_for(endpoint, &credential.key, credential.grant.as_deref());
            if let Some(until) = crate::fallback::cooldown_until(&cooldown_route) {
                let remaining = until.saturating_duration_since(Instant::now()).as_secs_f64().ceil() as u64;
                let mut failure = ProviderFailure::new(
                    FailureKind::RateLimit, format!("Provider requested a wait of {remaining} seconds before retrying"),
                );
                failure.retry_until = Some(until);
                failure.cooldown_route = Some(cooldown_route);
                return Err(failure.into());
            }
            let scope = hex(&route);
            // Routine renewal can change the credential after the caller assembled its transcript.
            let wire = self.prepare_request_wire(body, &mut compact, replay, &scope, &credential)?;
            let mut request = self.post(endpoint, wire, accept, &credential.key);
            if let Some(timeout) = timeout { request = request.timeout(timeout); }
            let attempt: Result<ModelResponse> = async {
                let response = Self::send_request(request, !credential.key.trim().is_empty(), self.config.kind).await?;
                match format {
                    RequestFormat::Json { limit } => Ok(ModelResponse::Json(Self::read_json(response, limit).await?)),
                    RequestFormat::Stream { keep_items, cache_refresh, .. } => {
                        let mut output = self.read_stream_with_items(
                            response, &mut emit, keep_items, &scope, cache_refresh,
                        ).await?;
                        output.rejected_reasoning = rejected_reasoning;
                        if compact.is_none() {
                            output.response_items.retain(|item| item["type"] != "compaction");
                        }
                        Ok(ModelResponse::Stream(output))
                    }
                }
            }.await;
            let error = match attempt {
                Ok(output) => return Ok((output, scope)),
                Err(error) => error,
            };
            let mut failure = match error.downcast::<ProviderFailure>() {
                Ok(failure) => failure,
                Err(error) => ProviderFailure::new(FailureKind::Permanent, format!("{error:#}")),
            };
            if let Some(attempt) = &compact {
                // Only the turn has the budget and readable history needed for a retry.
                attempt.check_rejection(&failure)?;
            }
            failure.cooldown_route = Some(cooldown_route);
            if !failure.committed && !matches!(format, RequestFormat::Stream { cache_refresh: true, .. }) {
                match credential.recover_rejected(&failure).await {
                    Ok(true) => continue,
                    Err(error) => failure.message.push_str(&format!(" (Could not renew the sign-in: {error:#})")),
                    Ok(false) => {}
                }
                if failure.kind == FailureKind::Transient && !transient_retry {
                    let delay = failure.retry_until.map_or(TRANSIENT_RETRY_DELAY, |until| until.saturating_duration_since(Instant::now()));
                    if delay <= MAX_RETRY_WAIT {
                        transient_retry = true;
                        tokio::time::sleep(delay).await;
                        continue;
                    }
                }
                if self.protocol == Protocol::Responses && !rejected_reasoning
                    && failure.status == Some(reqwest::StatusCode::BAD_REQUEST)
                    && responses_reasoning::discard_rejected_items(&anyhow!("{}", failure.message), body)
                {
                    if let Some(attempt) = compact.take() {
                        attempt.discard_reasoning()?;
                    }
                    self.discard_wire_continuation(body, true);
                    rejected_reasoning = true;
                    continue;
                }
            }
            if let Some(member) = &self.pool_member && failure.kind == FailureKind::Authentication {
                member.reject(&self.config)?;
            }
            failure.message = self.error_message(&failure.message);
            failure.plan_limit = self.plan_limit(failure.kind, &credential);
            let error = failure.into();
            crate::fallback::note_failure(self, &error);
            return Err(error);
        }
    }

    fn discard_wire_continuation(&self, body: &mut Value, keep_timing: bool) {
        if self.protocol == Protocol::Responses {
            if let Some(fields) = body.as_object_mut() { fields.remove("previous_response_id"); }
            if let Some(input) = body.get_mut("input").and_then(Value::as_array_mut) {
                input.retain_mut(|item| {
                    // A same-route retry needs the original deadline and its required ids.
                    if responses_reasoning::is_timing(item) { return keep_timing; }
                    if let Some(fields) = item.as_object_mut() { fields.remove("id"); }
                    !matches!(item["type"].as_str(), Some("reasoning" | "compaction"))
                });
            }
        } else if let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) {
            clear_replay(messages);
            if self.protocol == Protocol::Anthropic {
                for message in messages.iter_mut().filter(|message| message["role"] == "assistant") {
                    if let Some(content) = message["content"].as_array_mut() {
                        content.retain(|part| !matches!(part["type"].as_str(), Some("thinking" | "redacted_thinking")));
                    }
                }
            }
        }
    }

    async fn read_stream_with_items(
        &self,
        response: Response,
        emit: &mut impl FnMut(&str) -> Result<()>,
        keep_items: bool,
        scope: &str,
        cache_refresh: bool,
    ) -> Result<ProviderOutput> {
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        let media = content_type.split(';').next().unwrap_or_default().trim();
        // The request asked for an event stream. Some backends (ChatGPT's Codex endpoint) send one
        // with no Content-Type at all, or a generic binary type; only a named other type is refused.
        ensure!(
            media.is_empty()
                || media.eq_ignore_ascii_case("text/event-stream")
                || media.eq_ignore_ascii_case("application/octet-stream"),
            "Provider did not return a server-sent event stream (it answered with {media}); check its endpoint and streaming support"
        );
        let retry_after = retry_after(&response);
        let mut streamed_bytes = 0;
        let bytes = response.bytes_stream().map(move |chunk| -> Result<_> {
            let chunk = chunk.map_err(|_| transient("Provider stream interrupted"))?;
            streamed_bytes += chunk.len();
            ensure!(
                streamed_bytes <= MAX_STREAM_BYTES,
                "Provider stream exceeded the maximum size"
            );
            Ok(chunk)
        });
        let mut events = bytes.eventsource();
        // Paid maintenance must meter truncated responses. Ordinary turns
        // must still reject incomplete answers, including ones with usage.
        let mut openai = OpenAiStream {
            cache_refresh,
            reasoning_field: self.options.reasoning_field.clone().unwrap_or_default(),
            ..OpenAiStream::default()
        };
        let mut anthropic = AnthropicStream { cache_refresh, ..Default::default() };
        let mut responses = ResponsesStream {
            keep_items,
            aliases: self.aliases_reserved_tools(),
            sealing: self.compaction.triggers(),
            ..ResponsesStream::default()
        };
        let mut committed = false;
        let mut usage = None;
        let result = async {
            while let Some(event) = events.next().await {
                // Keep reflected parser and transport diagnostics out of the conversation.
                let event = event.map_err(|error| match error {
                    EventStreamError::Transport(error) => error,
                    _ => anyhow!("Provider stream interrupted or contained invalid event framing"),
                })?;
                if event.data.trim().is_empty() {
                    continue;
                }
                if event.event == "error" && self.protocol == Protocol::OpenAi {
                    let error: Value = serde_json::from_str(&event.data).unwrap_or(Value::Null);
                    return Err(provider_error(&error));
                }
                let done = match self.protocol {
                    Protocol::OpenAi => openai.accept(&event.data, emit),
                    Protocol::Anthropic => anthropic.accept(&event.data, emit),
                    Protocol::Responses => responses.accept(&event.data, emit),
                };
                committed |= match self.protocol {
                    Protocol::OpenAi => openai.content_bytes > 0 || !openai.calls.is_empty()
                        || openai.reasoning_content.as_ref().is_some_and(|text| !text.is_empty()),
                    Protocol::Anthropic => !anthropic.blocks.is_empty(),
                    Protocol::Responses => responses.has_output || responses.content_bytes > 0 || !responses.calls.is_empty(),
                };
                usage = match self.protocol {
                    Protocol::OpenAi => openai.usage,
                    Protocol::Anthropic => anthropic.usage,
                    Protocol::Responses => responses.usage,
                };
                if done? {
                    break;
                }
            }
            let reasoning_summary = std::mem::take(&mut responses.reasoning_summary);
            let response_items = std::mem::take(&mut responses.items);
            let call_extra_content: BTreeMap<String, Value> = std::mem::take(&mut openai.call_extra_content)
                .into_iter()
                .filter_map(|(idx, extra)| {
                    let id = openai.calls.get(&idx)?.id.clone();
                    (!id.is_empty()).then_some((id, extra))
                })
                .collect();
            let reasoning_content = openai.reasoning_content.take();
            let continuation = (reasoning_content.is_some() || !call_extra_content.is_empty()).then(|| {
                crate::history::ProviderContinuation {
                    route: scope.to_owned(),
                    reasoning_content: reasoning_content.unwrap_or_default(),
                    parts: Vec::new(),
                    call_extra_content,
                }
            });
            let truncated = openai.finish.as_deref() == Some("length");
            let calls = match self.protocol {
                Protocol::OpenAi => openai.finish(),
                Protocol::Anthropic => anthropic.finish(),
                Protocol::Responses => responses.finish(),
            };
            // Preserve the bill even when a maintenance response ends in failure.
            let (calls, maintenance_error) = match (calls, cache_refresh, usage) {
                (Err(error), true, Some(_)) => (Vec::new(), Some(error)),
                (result, _, _) => (result?, None),
            };
            Ok(ProviderOutput {
                usage, truncated, calls, maintenance_error, reasoning_summary, response_items, continuation,
                rejected_reasoning: false, replay_route: None, cache_body: None,
            })
        }.await;
        result.map_err(|error: anyhow::Error| {
            let mut failure = match error.downcast::<ProviderFailure>() {
                Ok(failure) => failure,
                Err(error) => ProviderFailure::new(FailureKind::Permanent, format!("{error:#}")),
            };
            failure.committed |= committed;
            failure.usage = usage;
            failure.set_retry_after(retry_after);
            failure.into()
        })
    }
}

/// Workspace headers the Codex backend reads from the OAuth JWT (agent/codex_headers.py).
pub(crate) fn codex_account_headers(token: &str) -> Vec<(&'static str, String)> {
    use base64::Engine;
    let Some(payload) = token.split('.').nth(1) else { return vec![] };
    let Ok(bytes) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')) else { return vec![] };
    let Ok(claims) = serde_json::from_slice::<Value>(&bytes) else { return vec![] };
    let auth = &claims["https://api.openai.com/auth"];
    let mut headers = vec![];
    if let Some(id) = auth["chatgpt_account_id"].as_str().filter(|s| !s.is_empty()) { headers.push(("ChatGPT-Account-ID", id.to_owned())); }
    if let Some(r) = auth["chatgpt_data_residency"].as_str().or(auth["chatgpt_compute_residency"].as_str()).filter(|s| !s.is_empty()) {
        headers.push(("x-openai-internal-codex-residency", r.to_owned()));
    }
    headers
}

/// Chat-completions messages → a Responses request (instructions + input items).
/// OpenCode Go reserves `web_search` and `search_files` on its Responses endpoints.
/// Alias them on the wire and map the model's calls back to Mercury's tool names.
const RESPONSES_RESERVED_TOOLS: [(&str, &str); 2] = [
    ("web_search", "mercury_web_search"),
    ("search_files", "mercury_search_files"),
];

fn responses_tool_alias(name: &str) -> Option<&'static str> {
    RESPONSES_RESERVED_TOOLS.iter()
        .find(|(local, _)| *local == name)
        .map(|(_, wire)| *wire)
}

fn responses_tool_local(name: &str) -> Option<&'static str> {
    RESPONSES_RESERVED_TOOLS.iter()
        .find(|(_, wire)| *wire == name)
        .map(|(local, _)| *local)
}

fn responses_body_aliased(
    model: &str,
    messages: Vec<Value>,
    tools: &[Value],
    aliases: bool,
) -> Value {
    let mut instructions = String::new();
    let mut input = vec![];
    for message in messages {
        match message["role"].as_str().unwrap_or_default() {
            "system" => { if !instructions.is_empty() { instructions.push_str("\n\n"); } instructions.push_str(message["content"].as_str().unwrap_or_default()); }
            "user" => {
                let content = match &message["content"] {
                    Value::String(text) => vec![json!({"type":"input_text","text":text})],
                    Value::Array(parts) => parts.iter().filter_map(|part| match part["type"].as_str() {
                        Some("text") => Some(json!({"type":"input_text","text":part["text"]})),
                        Some("image_url") => Some(json!({"type":"input_image","image_url":part["image_url"]["url"]})),
                        Some("input_audio") => {
                            let media = if part["input_audio"]["format"] == "wav" { "audio/wav" } else { "audio/mpeg" };
                            let data = part["input_audio"]["data"].as_str().unwrap_or_default();
                            Some(json!({"type":"input_audio","audio_url":format!("data:{media};base64,{data}")}))
                        }
                        _ => None,
                    }).collect(),
                    _ => vec![],
                };
                input.push(json!({"type":"message","role":"user","content":content}));
            }
            "assistant" => responses_reasoning::append_assistant(&mut input, &message),
            "tool" => {
                let output = if message["tool_media"].is_object() {
                    json!(crate::tool_media::provider_parts(&message["tool_media"], Protocol::Responses))
                } else { message["content"].clone() };
                input.push(json!({"type":"function_call_output","call_id":message["tool_call_id"],"output":output}));
            }
            _ => {}
        }
    }
    if aliases {
        for item in &mut input {
            if item["type"] == "function_call"
                && let Some(wire) = item["name"].as_str().and_then(responses_tool_alias)
            {
                item["name"] = json!(wire);
            }
        }
    }
    let tools: Vec<Value> = tools.iter().map(|t| {
        let name = t["function"]["name"].as_str().unwrap_or_default();
        let name = if aliases {
            responses_tool_alias(name).unwrap_or(name)
        } else {
            name
        };
        json!({"type":"function","name":name,"description":t["function"]["description"],"parameters":t["function"]["parameters"]})
    }).collect();
    let mut body = json!({"model":model,"instructions":instructions,"input":input,"stream":true,"store":false,"parallel_tool_calls":true});
    if !tools.is_empty() { body["tools"] = json!(tools); body["tool_choice"] = json!("auto"); }
    body
}

#[derive(Default)]
struct ResponsesStream {
    has_output: bool,
    calls: Vec<ToolCall>,
    content_bytes: usize,
    done: bool,
    reasoning_summary: String,
    keep_items: bool,
    aliases: bool,
    /// The request asked only for a checkpoint, so no answer is expected.
    sealing: bool,
    items: Vec<Value>,
    // Track each output item independently when one arrives as deltas and another as a whole item.
    shown: BTreeMap<(u64, usize), usize>,
    next_item: u64,
    usage: Option<crate::usage::Usage>,
}

fn completed_output(event: &Value) -> Option<&Vec<Value>> {
    event.pointer("/response/output").and_then(Value::as_array).filter(|items| !items.is_empty())
}

fn response_text(block: &Value) -> Option<&str> {
    match block["type"].as_str() {
        Some("output_text") => block["text"].as_str(),
        Some("refusal") => block["refusal"].as_str(),
        _ => None,
    }
}

pub(crate) struct ProviderOutput {
    /// What the provider reported spending on this request, when it reported anything.
    pub usage: Option<crate::usage::Usage>,
    pub continuation: Option<crate::history::ProviderContinuation>,
    pub calls: Vec<ToolCall>,
    pub reasoning_summary: String,
    response_items: Vec<Value>,
    pub rejected_reasoning: bool,
    pub replay_route: Option<String>,
    pub cache_body: Option<Value>,
    pub truncated: bool,
    pub maintenance_error: Option<anyhow::Error>,
}

impl ResponsesStream {
    fn record_call(&mut self, item: &Value) -> Result<()> {
        ensure!(self.calls.len() < MAX_TOOL_CALLS, "Too many tool calls in one response");
        let name = item["name"].as_str().unwrap_or_default();
        let name = if self.aliases {
            responses_tool_local(name).unwrap_or(name)
        } else {
            name
        };
        self.calls.push(ToolCall { id: item["call_id"].as_str().unwrap_or_default().to_owned(),
            name: name.to_owned(), arguments: item["arguments"].as_str().unwrap_or("{}").to_owned() });
        Ok(())
    }

    fn complete_message(&mut self, index: u64, item: &Value, emit: &mut impl FnMut(&str) -> Result<()>) -> Result<()> {
        for (part, block) in item["content"].as_array().into_iter().flatten().enumerate() {
            let text = response_text(block).unwrap_or_default();
            if text.is_empty() { continue; }
            let shown = self.shown.entry((index, part)).or_default();
            if *shown < text.len() {
                let remaining = text.get(*shown..).context("Inconsistent provider text boundary")?;
                emit_text(&mut self.content_bytes, remaining, emit)?;
                *shown = text.len();
            }
        }
        Ok(())
    }

    fn accept(&mut self, data: &str, emit: &mut impl FnMut(&str) -> Result<()>) -> Result<bool> {
        let event: Value = serde_json::from_str(data).map_err(|_| anyhow!("Invalid provider stream event"))?;
        let kind = event["type"].as_str().unwrap_or_default();
        responses_reasoning::check_deadline(&event)?;
        self.has_output |= kind.starts_with("response.output_")
            || kind.starts_with("response.reasoning")
            || kind.starts_with("response.function_call_arguments")
            || kind.starts_with("response.refusal")
            || kind.starts_with("response.content_part");
        if self.keep_items {
            match event["type"].as_str() {
                Some("response.output_item.done") => {
                    if let Some(item) = event.get("item") { self.items.push(item.clone()); }
                }
                Some("response.completed" | "response.done") => {
                    // Some providers end the stream with an empty output list: the items already
                    // streamed are then the response.
                    if let Some(items) = completed_output(&event) {
                        self.items.clone_from(items);
                    }
                }
                _ => {}
            }
        }
        let index = event["output_index"].as_u64().unwrap_or(self.next_item);
        if event["type"] == "response.output_item.done" { self.next_item = index.saturating_add(1); }
        // Every closing event can carry the bill, including one for an answer cut short.
        if let Some(usage) = event.pointer("/response/usage").and_then(crate::usage::Usage::responses) {
            self.usage = Some(usage);
        }
        match event["type"].as_str().unwrap_or_default() {
            // A refusal is the provider's answer: shown, not reported as an empty response.
            "response.output_text.delta" | "response.refusal.delta" => if let Some(delta) = event["delta"].as_str().filter(|delta| !delta.is_empty()) {
                let part = event["content_index"].as_u64().unwrap_or(0) as usize;
                emit_text(&mut self.content_bytes, delta, emit)?;
                *self.shown.entry((index, part)).or_default() += delta.len();
            },
            "response.reasoning_summary_text.delta" => if let Some(delta) = event["delta"].as_str() {
                let available = (8 * 1024usize).saturating_sub(self.reasoning_summary.len());
                self.reasoning_summary.push_str(&delta[..delta.floor_char_boundary(available.min(delta.len()))]);
            },
            "response.output_item.done" if event["item"]["type"] == "function_call" => {
                self.record_call(&event["item"])?;
            }
            "response.output_item.done" if event["item"]["type"] == "message" => {
                self.complete_message(index, &event["item"], emit)?;
            }
            "response.completed" | "response.done" => {
                if let Some(items) = completed_output(&event) {
                    let mut final_ids = HashSet::new();
                    for (index, item) in items.iter().enumerate() {
                        match item["type"].as_str() {
                            Some("message") => self.complete_message(index as u64, item, emit)?,
                            Some("function_call") => {
                                let id = item["call_id"].as_str().unwrap_or_default();
                                ensure!(final_ids.insert(id), "Duplicate tool-call ID in final output");
                                if !self.calls.iter().any(|call| call.id == id) { self.record_call(item)?; }
                            }
                            _ => {}
                        }
                    }
                }
                self.done = true;
                return Ok(true);
            }
            "response.failed" | "error" | "response.error" => {
                return Err(provider_error(event.pointer("/response/error").unwrap_or(&event)));
            }
            "response.incomplete" => bail!("The provider stopped this response early ({})", event.pointer("/response/incomplete_details/reason").and_then(Value::as_str).unwrap_or("incomplete")),
            _ => {}
        }
        Ok(false)
    }
    fn finish(self) -> Result<Vec<ToolCall>> {
        if !self.done {
            return Err(transient("Provider stream ended before the response completed"));
        }
        // The same contract as the other protocols: a usable answer, and well-formed calls.
        ensure!(
            self.sealing || !self.calls.is_empty() || self.content_bytes > 0,
            "Provider completed without returning a usable answer"
        );
        valid_calls(self.calls)
    }
}

pub(crate) async fn http_error(mut response: Response, authenticated: bool, kind: ProviderKind) -> anyhow::Error {
    let status = response.status();
    let retry_after = retry_after(&response);
    let invalid_bearer = authenticated && matches!(status.as_u16(), 400 | 403)
        && response.headers().get_all(reqwest::header::WWW_AUTHENTICATE).iter()
            .any(|header| header.to_str().is_ok_and(|value| value.to_ascii_lowercase().contains("invalid_token")));
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("unspecified")
        .to_owned();
    let mut data = Vec::new();
    while let Ok(Some(chunk)) = response.chunk().await {
        let remaining = 65_536usize.saturating_sub(data.len());
        data.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
        if data.len() >= 65_536 {
            break;
        }
    }
    let value = serde_json::from_slice::<Value>(&data).ok();
    if let Err(error) = responses_reasoning::check_deadline(value.as_ref().unwrap_or(&Value::Null)) {
        return ProviderFailure::new(FailureKind::Permanent, error.to_string()).into();
    }
    let retry_after = retry_after.with_body(value.as_ref().unwrap_or(&Value::Null));
    let reason = value.as_ref().and_then(|value| {
        value
            .pointer("/error/message")
            .and_then(Value::as_str)
            .or_else(|| value.pointer("/error/detail").and_then(Value::as_str))
            .or_else(|| value.get("error").and_then(Value::as_str))
            .or_else(|| value.get("message").and_then(Value::as_str))
            .or_else(|| value.get("detail").and_then(Value::as_str))
    });
    if kind.is_opencode_go()
        && let Some(error) = opencode_go_entitlement_error(status, reason, value.as_ref())
    {
        return error;
    }
    if kind.is_opencode_go()
        && status == reqwest::StatusCode::TOO_MANY_REQUESTS
        && opencode_go_quota_exhausted(reason, value.as_ref())
    {
        let mut failure = ProviderFailure::new(
            FailureKind::Quota,
            format!(
                "OpenCode Go usage limit reached — {}",
                reason.unwrap_or("wait for the current usage window to reset")
            ),
        );
        failure.status = Some(status);
        failure.set_retry_after(retry_after);
        return failure.into();
    }
    if kind.is_commandcode()
        && let Some(error) = commandcode_error(status, reason, value.as_ref())
    {
        return error;
    }
    let kind = if invalid_bearer {
        FailureKind::Authentication
    } else {
        classify_failure(Some(status), value.as_ref().unwrap_or(&Value::Null), reason.unwrap_or_default(), authenticated)
    };
    let failure = |message| {
        let mut failure = ProviderFailure::new(kind, message);
        failure.status = Some(status);
        failure.set_retry_after(retry_after);
        failure.into()
    };
    if let Some(detail) = upstream_detail(value.as_ref(), reason) {
        return failure(format!("Provider HTTP {status} — {detail}"));
    }
    let hint = match status.as_u16() {
        401 => "Authentication rejected; sign in again or check this endpoint's API key",
        403 => {
            "Inference access denied; check sign-in, inference scope, and access to the selected model"
        }
        404 => "Endpoint or model not found; check the provider URL and model ID",
        402 => "Provider quota or billing limit reached",
        429 => "Provider rate or usage limit reached; check the account quota",
        500..=599 => "Provider or gateway is unavailable; try again shortly",
        _ => "Request failed; check provider settings and credentials",
    };
    let format = if value.is_some() {
        "JSON error without a message"
    } else {
        "non-JSON error"
    };
    failure(format!("Provider HTTP {status} — {hint} ({format}; content type: {content_type})"))
}

/// What the provider said went wrong: its message, led by its error code when the message does
/// not already name it. The code is often the only actionable part (`insufficient_balance`).
fn upstream_detail(value: Option<&Value>, reason: Option<&str>) -> Option<String> {
    // The nested code wins when it is usable; a null, empty, numeric or malformed one falls back
    // to the top-level code instead of hiding it.
    let usable = |code: &&str| {
        (1..=64).contains(&code.len())
            && code.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
            && code.bytes().any(|byte| byte.is_ascii_alphabetic())
    };
    let code = value.and_then(|value| {
        [value.pointer("/error/code"), value.get("code")].into_iter()
            .find_map(|candidate| candidate.and_then(Value::as_str).filter(usable))
    });
    match (code, reason) {
        (Some(code), Some(reason)) if !reason.to_ascii_lowercase().contains(&code.to_ascii_lowercase()) => {
            Some(format!("{code}: {reason}"))
        }
        (_, Some(reason)) => Some(reason.to_owned()),
        (Some(code), None) => Some(code.to_owned()),
        (None, None) => None,
    }
}

/// Command Code error codes that need more than a generic class: `upgrade_required` is quota
/// with an actionable message, and `cmd_zdr_no_providers` is a fail-closed ZDR refusal that must
/// name the model and never silently downgrade.
fn commandcode_error(
    status: reqwest::StatusCode,
    reason: Option<&str>,
    value: Option<&Value>,
) -> Option<anyhow::Error> {
    let code = value.and_then(|value| {
        value
            .pointer("/error/code")
            .or_else(|| value.pointer("/error/type"))
            .or_else(|| value.get("code"))
            .or_else(|| value.get("type"))
            .and_then(Value::as_str)
    });
    let is = |name: &str| code.is_some_and(|code| code.eq_ignore_ascii_case(name));
    let failure = |kind: FailureKind, message: String| {
        let mut failure = ProviderFailure::new(kind, message);
        failure.status = Some(status);
        Some(failure.into())
    };
    if is("upgrade_required") {
        return failure(
            FailureKind::Quota,
            "Command Code uses Provider API credits on Go plans. Add credits to your plan at \
             https://commandcode.ai/studio — https://commandcode.ai/docs/provider"
                .into(),
        );
    }
    if is("cmd_zdr_no_providers") {
        let detail = reason.unwrap_or("this model has no zero-data-retention upstream today");
        return failure(
            FailureKind::Rejection,
            format!(
                "Zero Data Retention was requested, but the selected model has no ZDR-capable \
                 upstream: {detail}. Turn off ZDR for this model or pick another model. \
                 See https://commandcode.ai/docs/resources/zdr"
            ),
        );
    }
    None
}

/// A Go-window 429 is different from a per-model throttle: it means the rolling,
/// weekly, or monthly allowance is used up. Recognise the wording OpenCode and
/// OpenAI-compatible proxies use around usage meters.
fn opencode_go_quota_exhausted(reason: Option<&str>, value: Option<&Value>) -> bool {
    let code = value
        .and_then(|value| {
            value
                .pointer("/error/type")
                .or_else(|| value.pointer("/error/code"))
                .or_else(|| value.get("type"))
                .and_then(Value::as_str)
        })
        .unwrap_or_default()
        .to_ascii_lowercase();
    if matches!(code.as_str(), "usage_limit_reached" | "quota_exceeded" | "insufficient_quota") {
        return true;
    }
    let reason = reason.unwrap_or_default().to_ascii_lowercase();
    ["usage limit", "allowance", "monthly limit", "weekly limit", "5-hour", "rolling limit", "go limit", "quota", "rate-limited"]
        .iter()
        .any(|phrase| reason.contains(phrase))
}

/// OpenCode Go entitlement failures are final: they are not retried and do not fall back.
/// Invalid keys (401), workspace/model entitlement (403), and models outside the plan (400)
/// all reach the user as one clear message.
fn opencode_go_entitlement_error(
    status: reqwest::StatusCode,
    reason: Option<&str>,
    value: Option<&Value>,
) -> Option<anyhow::Error> {
    let code = value
        .and_then(|value| {
            value
                .pointer("/error/type")
                .or_else(|| value.pointer("/error/code"))
                .or_else(|| value.get("type"))
                .and_then(Value::as_str)
        })
        .filter(|code| !code.is_empty());
    let entitlement = code.is_some_and(|code| code.eq_ignore_ascii_case("EntitlementError"))
        || reason.is_some_and(|reason| {
            let reason = reason.to_ascii_lowercase();
            reason.contains("entitlement")
                || reason.contains("opencode go subscription")
                || reason.contains("isn't included")
                || reason.contains("is not included")
                || reason.contains("not included in opencode go")
        });
    let detail = match status.as_u16() {
        401 => reason.unwrap_or("OpenCode Go rejected this API key; check it in Provider settings"),
        403 => reason.unwrap_or("OpenCode Go subscription required"),
        400 if entitlement => reason.unwrap_or("This model isn't included in OpenCode Go"),
        _ => return None,
    };
    let code = code
        .filter(|code| code.eq_ignore_ascii_case("EntitlementError"))
        .map(|code| format!("{code}: "))
        .unwrap_or_default();
    Some(anyhow!("Provider HTTP {status} — {code}{detail}"))
}

mod retry;

fn retry_after(response: &Response) -> retry::Hints {
    retry::Hints::from_headers(response.headers())
}

#[cfg(test)]
mod tests;
