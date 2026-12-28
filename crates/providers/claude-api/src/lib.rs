//! Explicit, separately billed Anthropic API access. No CLI or login stores.
use mercury_engine::model_provider::{ModelProvider, Wire};

static CLAUDE: ModelProvider = ModelProvider {
    id: "claude-api",
    name: "Claude API (paid)",
    base_url: mercury_engine::ANTHROPIC,
    wire: Wire::Messages,
    key_env: "ANTHROPIC_API_KEY",
    accepts_key: |key| {
        key.strip_prefix("sk-ant-api")
            .is_some_and(|tail| !tail.is_empty() && !tail.contains(char::is_whitespace))
    },
};

pub fn register() -> anyhow::Result<()> {
    mercury_engine::model_provider::register(&CLAUDE)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mercury_engine::{Config, ProviderKind, model_provider::PluginId};

    #[test]
    fn model_provider_claude_api_accepts_only_explicit_api_credentials_at_its_pinned_url() {
        register().unwrap();
        register().unwrap();
        let id = PluginId::lookup("claude-api").unwrap();
        assert_eq!(id.provider().key_env, "ANTHROPIC_API_KEY");
        let mut config = Config {
            kind: ProviderKind::Plugin(id),
            model: "claude-fixture".into(),
            base_url: "https://api.anthropic.com/v1".into(),
            ..Config::default()
        };
        for key in [
            "",
            "sk-ant-oat01-test",
            "Bearer secret",
            "sk-ant-api",
            "sk-ant-api01-foo bar",
        ] {
            config.api_key = key.into();
            let reason = config.validate().unwrap_err().to_string();
            assert!(reason.contains("Subscription tokens are unsupported"));
            assert!(!reason.contains("secret"));
        }
        config.api_key = "sk-ant-api03-fixture".into();
        config.validate().unwrap();
        config.base_url = "https://example.org/v1".into();
        assert!(config.validate().is_err());
    }
}
