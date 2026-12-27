//! Optional public model metadata. This client never receives a CPA or billing key.
use super::{Metadata, efforts, number, read};
use mercury_engine::cliproxyapi::{CatalogMetadataPreference, CliproxyApiOptions, valid_group};
use reqwest::{Client, RequestBuilder};
use serde_json::{Map, Value};
use std::{
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

const URL: &str = "https://models.dev/api.json";
const LIMIT: usize = 16 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(3);
const TTL: Duration = Duration::from_secs(6 * 60 * 60);
const RETRY_DELAY: Duration = Duration::from_secs(5 * 60);

#[derive(Default)]
struct Registry {
    data: Option<Arc<Value>>,
    retry_at: Option<Instant>,
}

static CACHE: LazyLock<Mutex<Registry>> = LazyLock::new(Default::default);
static REFRESH: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static CLIENT: LazyLock<Option<Client>> = LazyLock::new(|| {
    Client::builder()
        .no_proxy()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()
});

fn request(client: &Client) -> RequestBuilder {
    client
        .get(URL)
        .header("accept", "application/json")
        .timeout(TIMEOUT)
}

pub(in crate) fn cached() -> Option<Arc<Value>> {
    CACHE.lock().expect("models.dev registry").data.clone()
}

pub(in crate) async fn load(settings: &CliproxyApiOptions) -> Option<Arc<Value>> {
    if !settings.metadata.values().any(|preference| {
        preference.catalog_provider.as_deref().is_some_and(valid_group)
    }) {
        return None;
    }
    let Ok(_refresh) = REFRESH.try_lock() else {
        return cached();
    };
    {
        let registry = CACHE.lock().expect("models.dev registry");
        if registry.retry_at.is_some_and(|retry| Instant::now() < retry) {
            return registry.data.clone();
        }
    }
    let entry = match CLIENT.as_ref() {
        Some(client) => read::<Value>(request(client), LIMIT)
            .await
            .ok()
            .filter(Value::is_object),
        None => None,
    };
    let mut registry = CACHE.lock().expect("models.dev registry");
    registry.retry_at = Some(Instant::now() + if entry.is_some() { TTL } else { RETRY_DELAY });
    if let Some(entry) = entry {
        registry.data = Some(Arc::new(entry));
    }
    registry.data.clone()
}

fn search<'a>(entries: &'a Map<String, Value>, id: &str) -> Option<&'a Value> {
    entries.get(id).or_else(|| {
        entries
            .iter()
            .find_map(|(key, value)| key.eq_ignore_ascii_case(id).then_some(value))
    })
}

fn provider_id(provider: &str) -> &str {
    match provider {
        "ai-gateway" => "vercel",
        "copilot" => "github-copilot",
        "fireworks" => "fireworks-ai",
        "gemini" => "google",
        "kilocode" => "kilo",
        "kimi" | "kimi-coding" | "kimi-coding-cn" | "moonshot" => "kimi-for-coding",
        "meta-ai" => "meta",
        "minimax-cn" | "minimax-oauth" => "minimax",
        "novita" => "novita-ai",
        "openai-api" | "openai-codex" => "openai",
        "opencode-zen" => "opencode",
        "qwen-oauth" => "alibaba",
        "xai-oauth" => "xai",
        id => id,
    }
}

fn lookup<'a>(registry: &'a Value, provider: &str, model: &str) -> Option<&'a Value> {
    if !valid_group(provider) {
        return None;
    }
    let provider = registry.get(provider_id(provider))?;
    search(provider.get("models")?.as_object()?, model)
}

fn text(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|value| !value.is_empty() && value.len() <= 128 && !value.chars().any(char::is_control))
        .map(str::to_owned)
}

fn modality(input: &Value, target: &str) -> Option<bool> {
    let input = input.as_array()?;
    Some(input.iter().any(|mode| mode.as_str() == Some(target)))
}

fn named_efforts(value: &Value) -> Option<Vec<String>> {
    let raw = value.as_array()?;
    let parsed = efforts(raw.iter().filter_map(Value::as_str));
    (raw.is_empty() || !parsed.is_empty()).then_some(parsed)
}

fn external(row: &Value) -> Metadata {
    let input = &row["modalities"]["input"];
    let output = &row["modalities"]["output"];
    let levels = named_efforts(&row["reasoning_efforts"]);
    Metadata {
        context_length: number(&row["limit"]["context"]),
        max_output_tokens: number(&row["limit"]["output"]),
        supports_vision: modality(input, "image"),
        supports_pdf: modality(input, "pdf"),
        supports_audio: modality(input, "audio"),
        supports_image_output: modality(output, "image"),
        supports_structured_output: row["structured_output"].as_bool(),
        supports_tools: row["tool_call"].as_bool(),
        supports_reasoning: row["reasoning"].as_bool(),
        reasoning_efforts: levels,
        model_family: text(&row["family"]),
    }
}

fn model_override(row: &Value) -> Metadata {
    let levels = named_efforts(&row["reasoning_efforts"]);
    Metadata {
        context_length: number(&row["context_window"]),
        max_output_tokens: number(&row["max_output_tokens"]),
        supports_vision: row["supports_vision"].as_bool(),
        supports_pdf: row["supports_pdf"].as_bool(),
        supports_audio: row["supports_audio"].as_bool(),
        supports_image_output: row["supports_image_output"].as_bool(),
        supports_structured_output: row["supports_structured_output"].as_bool(),
        supports_tools: row["supports_tools"].as_bool(),
        supports_reasoning: row["supports_reasoning"].as_bool().or_else(|| {
            levels.as_ref().is_some_and(|levels| !levels.is_empty()).then_some(true)
        }),
        reasoning_efforts: levels,
        model_family: text(&row["model_family"]),
    }
}

pub(in crate) fn project(
    id: &str,
    disclosed: &Metadata,
    preference: Option<&CatalogMetadataPreference>,
    registry: Option<&Value>,
) -> Metadata {
    let Some(preference) = preference else { return disclosed.clone(); };
    let external_row = registry.zip(preference.catalog_provider.as_deref())
        .and_then(|(registry, provider)| lookup(registry, provider, id));
    let mut metadata = external_row.map(external).unwrap_or_default();
    if external_row.is_none()
        && let Some(default) = preference.model_overrides.get("_default")
    {
        metadata.merge(model_override(default));
    }
    metadata.merge(disclosed.clone());
    let explicit = preference.model_overrides.get(id).or_else(|| {
        preference.model_overrides.iter().find_map(|(name, value)| {
            name.eq_ignore_ascii_case(id).then_some(value)
        })
    });
    if let Some(explicit) = explicit {
        metadata.merge(model_override(explicit));
    }
    metadata
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_registry_request_has_no_provider_credentials() {
        let request = request(&Client::new()).build().unwrap();
        assert_eq!(request.url().as_str(), URL);
        assert_eq!(request.headers().len(), 1);
        assert_eq!(request.headers()["accept"], "application/json");
    }
}
