//! Native model-provider extensions. Only the assembly can register code. A package
//! manifest, catalog response or saved setting cannot install or redirect a provider.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    sync::{LazyLock, RwLock},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Wire {
    Messages,
    ChatCompletions,
}

/// One fixed API-key route. The engine owns HTTP, streaming, tools and session state.
pub struct ModelProvider {
    pub id: &'static str,
    pub name: &'static str,
    pub base_url: &'static str,
    pub wire: Wire,
    pub key_env: &'static str,
    pub accepts_key: fn(&str) -> bool,
}

type Registry = BTreeMap<&'static str, &'static ModelProvider>;
static PROVIDERS: LazyLock<RwLock<Registry>> = LazyLock::new(Default::default);

pub const DIRECTSDK_NOTICE: &str = "Claude Subscription DirectSDK is unavailable. Mercury cannot use a Claude Pro or Max login. No request was sent. Select Claude API separately for paid API usage.";

pub fn is_directsdk(id: &str) -> bool {
    matches!(
        id,
        "claude-subscription-directsdk"
            | "claude-subscription-directsdk-experimental"
            | "claude-directsdk"
    )
}

/// Register once at startup. Repeated registration of the same static is idempotent.
pub fn register(plugin: &'static ModelProvider) -> Result<crate::ProviderKind> {
    let id = plugin.id;
    ensure!(!is_directsdk(id), DIRECTSDK_NOTICE);
    ensure!(
        !matches!(
            id,
            "auto" | "cliproxyapi" | "opencode_go" | "commandcode" | "unavailable"
        ),
        "Reserved provider ID"
    );
    ensure!(
        (1..=64).contains(&id.len())
            && id
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-'),
        "Invalid provider ID"
    );
    ensure!(
        !plugin.name.trim().is_empty()
            && plugin.key_env.ends_with("_API_KEY")
            && plugin
                .key_env
                .bytes()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_'),
        "Invalid provider metadata"
    );
    let url = reqwest::Url::parse(plugin.base_url)?;
    ensure!(
        url.scheme() == "https"
            || (url.scheme() == "http" && matches!(url.host_str(), Some("127.0.0.1" | "[::1]"))),
        "Model providers require HTTPS or loopback"
    );
    ensure!(
        url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "Invalid model provider URL"
    );
    ensure!(
        plugin.base_url == url.as_str().trim_end_matches('/'),
        "Use a canonical model provider URL without trailing slashes"
    );
    let mut registry = PROVIDERS.write().expect("model provider registry");
    let current = registry.entry(id).or_insert(plugin);
    ensure!(
        std::ptr::eq(*current, plugin),
        "Model provider ID already registered"
    );
    Ok(crate::ProviderKind::Plugin(PluginId(id)))
}

pub fn registered() -> Vec<PluginId> {
    PROVIDERS
        .read()
        .expect("model provider registry")
        .keys()
        .map(|id| PluginId(id))
        .collect()
}

/// Resolve only trusted, registered names. Unknown strings never become Auto.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct PluginId(&'static str);

impl<'de> Deserialize<'de> for PluginId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let id = String::deserialize(deserializer)?;
        Self::lookup(&id).map_err(serde::de::Error::custom)
    }
}

pub(crate) fn owns_key_env(key: &str) -> bool {
    PROVIDERS
        .read()
        .expect("model provider registry")
        .values()
        .any(|plugin| key.eq_ignore_ascii_case(plugin.key_env))
}

impl PluginId {
    pub fn lookup(id: &str) -> Result<Self, &'static str> {
        if is_directsdk(id) {
            return Err(DIRECTSDK_NOTICE);
        }
        PROVIDERS
            .read()
            .expect("model provider registry")
            .get(id)
            .map(|plugin| Self(plugin.id))
            .ok_or("Invalid MERCURY_PROVIDER_KIND or unregistered model provider")
    }

    pub fn as_str(self) -> &'static str {
        self.0
    }

    pub fn provider(self) -> &'static ModelProvider {
        PROVIDERS.read().expect("model provider registry")[self.0]
    }
}

/// Inspect the v2 header only. Commands, dependencies and configuration in the
/// rest of the file are never interpreted as permissions or runtime settings.
#[derive(Debug, Deserialize, PartialEq)]
pub struct Manifest {
    pub name: String,
    pub version: String,
    pub manifest_version: u32,
    kind: String,
}

impl Manifest {
    pub fn discover(yaml: &str) -> Result<Option<Self>> {
        if !yaml.contains("model-provider") {
            return Ok(None);
        }
        let metadata: serde_yaml::Value =
            serde_yaml::from_str(yaml).map_err(|_| anyhow::anyhow!("Invalid plugin metadata"))?;
        if metadata["kind"].as_str() != Some("model-provider") {
            return Ok(None);
        }
        let header: Self = serde_yaml::from_value(metadata)
            .map_err(|_| anyhow::anyhow!("Invalid model-provider manifest"))?;
        ensure!(
            header.manifest_version == 2,
            "Unsupported model-provider manifest version"
        );
        Ok(Some(header))
    }

    pub fn installation_notice(&self) -> String {
        match PluginId::lookup(&self.name) {
            Ok(id) => format!(
                "{} is already bundled. Select it in API keys. No package was installed.",
                id.provider().name
            ),
            Err(reason) if is_directsdk(&self.name) => reason.into(),
            Err(_) => {
                "This model provider requires a native Mercury adapter. No package was installed."
                    .into()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Config, ProviderKind,
        fallback::{Chain, FallbackProvider},
        models::GenerationOptions,
    };
    use std::collections::HashSet;

    const FIXTURE_DATA: ModelProvider = ModelProvider {
        id: "fixture-native-model",
        name: "Fixture",
        base_url: "http://127.0.0.1:1/v1",
        wire: Wire::ChatCompletions,
        key_env: "FIXTURE_MODEL_API_KEY",
        accepts_key: |key| key == "fixture",
    };

    static FIXTURE: ModelProvider = FIXTURE_DATA;

    #[test]
    fn unknown_native_provider_and_directsdk_have_distinct_installation_guidance() {
        let mut manifest = Manifest {
            name: "no-such-native-provider".into(),
            kind: "model-provider".into(),
            version: "1".into(),
            manifest_version: 1,
        };
        assert!(manifest.installation_notice().contains("requires a native Mercury adapter"));
        manifest.name = "claude-directsdk".into();
        assert_eq!(manifest.installation_notice(), DIRECTSDK_NOTICE);
    }

    #[test]
    fn registration_is_idempotent_and_cannot_replace_an_existing_adapter() {
        let kind = register(&FIXTURE).unwrap();
        assert_eq!(register(&FIXTURE).unwrap(), kind);
        assert_eq!(serde_json::to_value(kind).unwrap(), FIXTURE.id);
        assert_eq!(
            serde_json::from_value::<ProviderKind>(serde_json::json!(FIXTURE.id)).unwrap(),
            kind
        );
        assert!(registered().iter().any(|id| id.as_str() == FIXTURE.id));
        static OTHER: ModelProvider = ModelProvider {
            name: "Other",
            ..FIXTURE_DATA
        };
        assert!(register(&OTHER).is_err());
        static WRONG: ModelProvider = ModelProvider {
            id: "auto",
            ..FIXTURE_DATA
        };
        assert!(register(&WRONG).is_err());
        static UNSAFE: ModelProvider = ModelProvider {
            id: "http-test",
            base_url: "http://example.test/v1",
            ..FIXTURE_DATA
        };
        assert!(register(&UNSAFE).is_err());
        assert_eq!(
            PluginId::lookup(FIXTURE.id).unwrap().provider().name,
            "Fixture"
        );
        for id in ["unknown", "claude-subscription-directsdk-experimental"] {
            assert!(serde_json::from_value::<ProviderKind>(serde_json::json!(id)).is_err());
        }
        let env = crate::environment::plugin_process(
            [(FIXTURE.key_env.into(), "fixture".into())],
            &[],
            crate::environment::Inherit::Plugin,
        );
        assert!(env.is_empty());
    }

    #[tokio::test]
    async fn explicit_model_provider_cannot_enter_or_leave_via_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("providers");
        let store = crate::credentials::EndpointStore::open(&home).unwrap();
        std::fs::write(home.join(".sealed-in-tests"), []).unwrap();
        let config = Config {
            kind: register(&FIXTURE).unwrap(),
            base_url: FIXTURE.base_url.into(),
            model: "model".into(),
            api_key: "fixture".into(),
            ..Default::default()
        };
        let saved = store.save(None, "Fixture", &config).unwrap();
        assert!(store.credential(FIXTURE.base_url).unwrap().is_none());
        let routes = vec![FallbackProvider {
            provider: format!("endpoint:{}", saved.id),
            model: config.model.clone(),
            provider_group: None,
            api_mode: None,
            base_url: None,
        }];
        for kind in [config.kind, ProviderKind::Unavailable] {
            let primary = Config {
                kind,
                ..config.clone()
            };
            assert!(!Chain::new(primary, GenerationOptions::default(), routes.clone()).has_next());
        }
        let mut chain = Chain::new(Config::default(), GenerationOptions::default(), routes);
        assert!(chain.next(dir.path(), &mut HashSet::new()).await.is_none());
        assert!(
            chain
                .exhaustion_error(anyhow::anyhow!("unavailable"))
                .to_string()
                .contains("select this provider explicitly")
        );
    }
}
