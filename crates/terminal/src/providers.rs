//! Explicit terminal provider selection. Credentials stay out of argv and listings.
use anyhow::{Context, Result, ensure};
use mercury_engine::{ANTHROPIC, Config, GOOGLE_AI_STUDIO, HARYAI, MARTLLM, OPENAI, OPENROUTER};
use std::path::Path;

pub(crate) const PRESETS: &[(&str, &str, &str)] = &[
    ("anthropic", ANTHROPIC, "ANTHROPIC_API_KEY"),
    ("openai", OPENAI, "OPENAI_API_KEY"),
    ("openrouter", OPENROUTER, "OPENROUTER_API_KEY"),
    ("gemini", GOOGLE_AI_STUDIO, "GEMINI_API_KEY"),
    ("martllm", MARTLLM, "MARTLLM_API_KEY"),
    ("haryai", HARYAI, "HARYAI_API_KEY"),
];

pub fn list() -> Result<()> {
    output_line!("Mercury providers for chat and tui\n");
    for (name, url, key) in PRESETS {
        output_line!("{name:12} {key:20} {url}");
    }
    output_line!(
        "configured   Current profile and MERCURY_* environment\n\nUse --provider NAME --model ID with a new chat or tui.\nAPI usage may incur charges. Claude API billing is separate from Pro and Max."
    );
    Ok(())
}

pub fn select(root: &Path, name: &str, model: &str) -> Result<Config> {
    resolve(root, name, model, |key| std::env::var(key).ok())
}

fn resolve(
    root: &Path,
    name: &str,
    model: &str,
    read: impl FnOnce(&str) -> Option<String>,
) -> Result<Config> {
    ensure!(
        !model.trim().is_empty() && !model.contains(char::is_control),
        "Specify a non-empty model ID"
    );
    let mut config = if name == "configured" {
        Config::from_profile_env(Some(root))
    } else {
        let &(_, url, key) = PRESETS
            .iter()
            .find(|row| row.0 == name)
            .context("Unknown provider. Run 'mercury-cli providers' to list supported names")?;
        let api_key = read(key)
            .filter(|v| !v.trim().is_empty())
            .with_context(|| format!("Set {key} for {name}. API usage may incur charges."))?;
        Config {
            base_url: url.to_owned(),
            api_key,
            ..Config::default()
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
    fn named_providers_only_read_their_own_key() {
        for &(name, url, key) in PRESETS {
            let config = resolve(Path::new("."), name, "sample-model", |k| {
                assert_eq!(k, key);
                Some("fixture".into())
            })
            .unwrap();
            assert_eq!(config.base_url, url);
            assert_eq!(config.model, "sample-model");
            assert_eq!(config.api_key, "fixture");
        }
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
            assert!(resolve(Path::new("."), "anthropic", "m", |_| key).is_err());
        }
    }
}
