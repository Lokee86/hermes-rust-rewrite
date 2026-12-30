//! Explicit terminal provider selection. Credentials stay out of argv and listings.
use anyhow::{Context, Result, ensure};
use mercury_engine::{
    ANTHROPIC, CLIPROXYAPI, COMMANDCODE, Config, GOOGLE_AI_STUDIO, HARYAI, MARTLLM, OPENAI,
    OPENCODE_GO, OPENROUTER, ProviderKind,
};
use std::path::Path;

/// Resolved provider configuration for a new terminal conversation.
pub(crate) type Route = Config;

pub(crate) struct Preset {
    pub id: &'static str,
    pub title: &'static str,
    url: &'static str,
    pub key: Option<&'static str>,
    kind: ProviderKind,
}

impl Preset {
    pub fn hint(&self) -> &'static str {
        match self.key {
            Some(k) if std::env::var(k).is_ok_and(|v| !v.trim().is_empty()) => "Key detected",
            Some(_) => "API key required",
            None if self.id == "nous" => "Profile sign-in",
            None => "Local server",
        }
    }
}

pub(crate) const PRESETS: &[Preset] = &[
    Preset {
        id: "anthropic",
        title: "Anthropic",
        url: ANTHROPIC,
        key: Some("ANTHROPIC_API_KEY"),
        kind: ProviderKind::Auto,
    },
    Preset {
        id: "openai",
        title: "OpenAI",
        url: OPENAI,
        key: Some("OPENAI_API_KEY"),
        kind: ProviderKind::Auto,
    },
    Preset {
        id: "openrouter",
        title: "OpenRouter",
        url: OPENROUTER,
        key: Some("OPENROUTER_API_KEY"),
        kind: ProviderKind::Auto,
    },
    Preset {
        id: "gemini",
        title: "Google AI Studio",
        url: GOOGLE_AI_STUDIO,
        key: Some("GEMINI_API_KEY"),
        kind: ProviderKind::Auto,
    },
    Preset {
        id: "martllm",
        title: "MartLLM",
        url: MARTLLM,
        key: Some("MARTLLM_API_KEY"),
        kind: ProviderKind::Auto,
    },
    Preset {
        id: "haryai",
        title: "HaryAI",
        url: HARYAI,
        key: Some("HARYAI_API_KEY"),
        kind: ProviderKind::Auto,
    },
    Preset {
        id: "nous",
        title: "Nous Portal",
        url: mercury_engine::portal::INFERENCE,
        key: None,
        kind: ProviderKind::Auto,
    },
    Preset {
        id: "opencode-go",
        title: "OpenCode Go",
        url: OPENCODE_GO,
        key: Some("OPENCODE_GO_API_KEY"),
        kind: ProviderKind::OpenCodeGo,
    },
    Preset {
        id: "commandcode",
        title: "Command Code",
        url: COMMANDCODE,
        key: Some("COMMAND_CODE_API_KEY"),
        kind: ProviderKind::CommandCode,
    },
    Preset {
        id: "ollama",
        title: "Ollama",
        url: "http://127.0.0.1:11434/v1",
        key: None,
        kind: ProviderKind::Auto,
    },
    Preset {
        id: "lmstudio",
        title: "LM Studio",
        url: "http://127.0.0.1:1234/v1",
        key: None,
        kind: ProviderKind::Auto,
    },
    Preset {
        id: "llamacpp",
        title: "llama.cpp",
        url: "http://127.0.0.1:8080/v1",
        key: None,
        kind: ProviderKind::Auto,
    },
    Preset {
        id: "vllm",
        title: "vLLM",
        url: "http://127.0.0.1:8000/v1",
        key: None,
        kind: ProviderKind::Auto,
    },
    Preset {
        id: "cliproxyapi",
        title: "CLIProxyAPI",
        url: CLIPROXYAPI,
        key: Some("CLIPROXYAPI_API_KEY"),
        kind: ProviderKind::CliProxyApi,
    },
    Preset {
        id: "deepseek",
        title: "DeepSeek",
        url: "https://api.deepseek.com/v1",
        key: Some("DEEPSEEK_API_KEY"),
        kind: ProviderKind::Auto,
    },
    Preset {
        id: "xai",
        title: "xAI",
        url: "https://api.x.ai/v1",
        key: Some("XAI_API_KEY"),
        kind: ProviderKind::Auto,
    },
    Preset {
        id: "groq",
        title: "Groq",
        url: "https://api.groq.com/openai/v1",
        key: Some("GROQ_API_KEY"),
        kind: ProviderKind::Auto,
    },
    Preset {
        id: "zai",
        title: "Z.AI / GLM",
        url: "https://api.z.ai/api/paas/v4",
        key: Some("GLM_API_KEY"),
        kind: ProviderKind::Auto,
    },
    Preset {
        id: "kimi-coding",
        title: "Kimi / Moonshot",
        url: "https://api.moonshot.ai/v1",
        key: Some("KIMI_API_KEY"),
        kind: ProviderKind::Auto,
    },
    Preset {
        id: "kimi-coding-cn",
        title: "Moonshot China",
        url: "https://api.moonshot.cn/v1",
        key: Some("KIMI_CN_API_KEY"),
        kind: ProviderKind::Auto,
    },
    Preset {
        id: "alibaba",
        title: "Qwen Cloud",
        url: "https://dashscope-intl.aliyuncs.com/compatible-mode/v1",
        key: Some("DASHSCOPE_API_KEY"),
        kind: ProviderKind::Auto,
    },
    Preset {
        id: "alibaba-coding-plan",
        title: "Alibaba Coding Plan",
        url: "https://coding-intl.dashscope.aliyuncs.com/v1",
        key: Some("ALIBABA_CODING_PLAN_API_KEY"),
        kind: ProviderKind::Auto,
    },
    Preset {
        id: "arcee",
        title: "Arcee AI",
        url: "https://api.arcee.ai/api/v1",
        key: Some("ARCEEAI_API_KEY"),
        kind: ProviderKind::Auto,
    },
    Preset {
        id: "gmi",
        title: "GMI Cloud",
        url: "https://api.gmi-serving.com/v1",
        key: Some("GMI_API_KEY"),
        kind: ProviderKind::Auto,
    },
    Preset {
        id: "ai-gateway",
        title: "Vercel AI Gateway",
        url: "https://ai-gateway.vercel.sh/v1",
        key: Some("AI_GATEWAY_API_KEY"),
        kind: ProviderKind::Auto,
    },
    Preset {
        id: "opencode-zen",
        title: "OpenCode Zen",
        url: "https://opencode.ai/zen/v1",
        key: Some("OPENCODE_ZEN_API_KEY"),
        kind: ProviderKind::Auto,
    },
    Preset {
        id: "kilocode",
        title: "Kilo Code",
        url: "https://api.kilo.ai/api/gateway",
        key: Some("KILOCODE_API_KEY"),
        kind: ProviderKind::Auto,
    },
    Preset {
        id: "huggingface",
        title: "Hugging Face",
        url: "https://router.huggingface.co/v1",
        key: Some("HF_TOKEN"),
        kind: ProviderKind::Auto,
    },
    Preset {
        id: "xiaomi",
        title: "Xiaomi MiMo",
        url: "https://api.xiaomimimo.com/v1",
        key: Some("XIAOMI_API_KEY"),
        kind: ProviderKind::Auto,
    },
    Preset {
        id: "tencent-tokenhub",
        title: "Tencent TokenHub",
        url: "https://tokenhub.tencentmaas.com/v1",
        key: Some("TOKENHUB_API_KEY"),
        kind: ProviderKind::Auto,
    },
    Preset {
        id: "fireworks",
        title: "Fireworks AI",
        url: "https://api.fireworks.ai/inference/v1",
        key: Some("FIREWORKS_API_KEY"),
        kind: ProviderKind::Auto,
    },
];

pub(crate) fn device_accounts() -> impl Iterator<Item = &'static mercury_engine::accounts::Provider>
{
    mercury_engine::accounts::CATALOG
        .iter()
        .filter(|p| p.flow == mercury_engine::accounts::Flow::DeviceCode)
}

pub(crate) fn store(root: &Path) -> Result<mercury_engine::credentials::EndpointStore> {
    mercury_engine::credentials::EndpointStore::open(&root.join("providers"))
}

pub fn list() -> Result<()> {
    output_line!("Mercury providers for chat\n");
    for preset in PRESETS {
        output_line!(
            "{:20} {:28} {}",
            preset.id,
            preset.key.unwrap_or_else(|| preset.hint()),
            preset.url
        );
    }
    for account in device_accounts() {
        output_line!(
            "{:20} {:28} {}",
            account.id,
            "Device sign-in",
            account.base_url
        );
    }
    output_line!(
        "custom               MERCURY_BASE_URL and optional MERCURY_API_KEY\nconfigured           Current profile and MERCURY_* environment\n\nUse --provider NAME --model ID with a new chat.\nAPI usage may incur charges. Claude API billing is separate from Pro and Max."
    );
    Ok(())
}

pub fn select(root: &Path, name: &str, model: &str) -> Result<Route> {
    if name == "nous" {
        ensure!(
            root.join("portal-oauth.json").is_file(),
            "Run mercury setup and sign in to Nous Portal for this profile"
        );
    }
    resolve(root, name, model, |key| std::env::var(key).ok())
}

pub(crate) fn with_key(root: &Path, id: &str, key: &str, value: String) -> Result<Route> {
    resolve(root, id, "catalog-discovery", |env| {
        (env == key).then(|| value.clone())
    })
}

fn resolve(
    root: &Path,
    name: &str,
    model: &str,
    read: impl Fn(&str) -> Option<String>,
) -> Result<Route> {
    ensure!(
        !model.trim().is_empty() && !model.contains(char::is_control),
        "Specify a non-empty model ID"
    );
    let mut config = if let Some(id) = name.strip_prefix("saved:") {
        store(root)?.config(id)?
    } else if let Some(account) = device_accounts().find(|p| p.id == name) {
        Config {
            base_url: account.base_url.into(),
            ..Config::default()
        }
    } else if name == "configured" {
        Config::from_profile_env(Some(root))
    } else if name == "custom" {
        Config {
            base_url: read("MERCURY_BASE_URL")
                .filter(|s| !s.trim().is_empty())
                .context("Set MERCURY_BASE_URL for the custom endpoint")?,
            api_key: read("MERCURY_API_KEY").unwrap_or_default(),
            ..Default::default()
        }
    } else {
        let preset = PRESETS
            .iter()
            .find(|row| row.id == name)
            .context("Unknown provider. Run 'mercury-cli providers' to list supported names")?;
        let api_key = match preset.key {
            Some(key) => read(key)
                .filter(|v| !v.trim().is_empty())
                .with_context(|| format!("Set {key} for {name}. API usage may incur charges."))?,
            None => String::new(),
        };
        Config {
            base_url: preset.url.to_owned(),
            api_key,
            kind: preset.kind,
            ..Default::default()
        }
    };
    config.model = model.trim().to_owned();
    config.validate()?;
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn discovery_uses_only_the_key_selected_for_that_provider() {
        let preset = |id: &str| PRESETS.iter().find(|p| p.id == id).unwrap().hint();
        let unset = Preset {
            id: "fixture",
            title: "Fixture",
            url: "",
            key: Some("MERCURY_TEST_MISSING_KEY_HINT"),
            kind: ProviderKind::Auto,
        };
        assert_eq!(unset.hint(), "API key required");
        assert_eq!(preset("nous"), "Profile sign-in");
        assert_eq!(preset("ollama"), "Local server");
        let root = Path::new(".");
        assert_eq!(
            with_key(root, "openai", "OPENAI_API_KEY", "fixture".into())
                .unwrap()
                .api_key,
            "fixture"
        );
        assert!(with_key(root, "openai", "ANTHROPIC_API_KEY", "fixture".into()).is_err());
        let cfg = resolve(root, "custom", "m", |key| match key {
            "MERCURY_BASE_URL" => Some("http://127.0.0.1:4321/v1".into()),
            "MERCURY_API_KEY" => Some("local".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(cfg.api_key, "local");
    }

    #[test]
    fn device_routes_are_distinct_from_key_routes() {
        let mut count = 0;
        for account in device_accounts() {
            assert!(!PRESETS.iter().any(|p| p.id == account.id));
            let cfg = resolve(Path::new("."), account.id, "model", |_| {
                panic!("unexpected key read")
            })
            .unwrap();
            assert!(cfg.api_key.is_empty());
            assert_eq!(cfg.base_url, account.base_url);
            count += 1;
        }
        assert!(count > 0);
        let tmp = tempfile::tempdir().unwrap();
        assert!(select(tmp.path(), "nous", "auto").is_err());
    }

    #[test]
    fn named_providers_only_read_their_own_key() {
        let mut ids = std::collections::HashSet::new();
        for preset in PRESETS {
            assert!(ids.insert(preset.id));
            let config = resolve(Path::new("."), preset.id, "sample-model", |k| {
                assert_eq!(Some(k), preset.key);
                Some("fixture".into())
            })
            .unwrap();
            assert_eq!(config.base_url, preset.url);
            assert_eq!(config.kind, preset.kind);
            assert_eq!(config.model, "sample-model");
            assert_eq!(
                config.api_key,
                if preset.key.is_some() { "fixture" } else { "" }
            );
            if preset.key.is_some() {
                assert!(resolve(Path::new("."), preset.id, "m", |_| None).is_err());
            }
        }
    }
    #[test]
    fn custom_never_inherits_vendor_keys_or_falls_back() {
        assert!(resolve(Path::new("."), "custom", "m", |_| None).is_err());
        let config = resolve(Path::new("."), "custom", "m", |name| match name {
            "MERCURY_BASE_URL" => Some("http://127.0.0.1:4321/v1".into()),
            "MERCURY_API_KEY" => None,
            _ => panic!("vendor credential read"),
        })
        .unwrap();
        assert!(config.api_key.is_empty());
        assert_eq!(config.base_url, "http://127.0.0.1:4321/v1");
    }
    #[test]
    fn unknown_provider_missing_credentials_and_invalid_model_fail_closed() {
        for (name, model) in [("unlisted", "m"), ("anthropic", ""), ("openai", "m\nx")] {
            assert!(
                resolve(Path::new("."), name, model, |_| panic!(
                    "unexpected key read"
                ))
                .is_err()
            );
        }
        for key in [None, Some("  ".into())] {
            assert!(resolve(Path::new("."), "anthropic", "m", |_| key.clone()).is_err());
        }
    }
}
