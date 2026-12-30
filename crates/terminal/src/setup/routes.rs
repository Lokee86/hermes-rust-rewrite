//! Authenticate a chosen route, then discover chat models without sending a prompt.
use super::{ask, auth, picker};
use crate::providers::{self, PRESETS, Route};
use anyhow::{Result, ensure};
use std::{path::Path, time::Duration};

pub(super) struct Choice {
    id: String,
    title: String,
    config: Route,
    persist: bool,
}

impl Choice {
    pub(super) fn review(&self) {
        eprintln!(
            "     Provider   {}\n     Model      {}",
            self.title, self.config.model
        );
        if self.persist {
            eprintln!("     Save this endpoint in the profile's provider store.");
        }
        eprintln!("     A new chat can reconfigure this profile's gateway.");
    }

    pub(super) fn finish(self, root: &Path) -> Result<(String, String)> {
        let name = if self.persist {
            let entry = providers::store(root)?.save(None, &self.title, &self.config)?;
            format!("saved:{}", entry.id)
        } else {
            self.id
        };
        Ok((name, self.config.model))
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 512
        && !id.starts_with("sk-")
        && !id.contains(char::is_control)
        && !id.contains(char::is_whitespace)
}

fn manual(prior: Option<&str>, read: impl FnOnce(&str) -> Result<String>) -> Result<String> {
    eprintln!("  Enter a model ID only. Never paste a key here.");
    let value = read(if prior.is_some() {
        "Model [Enter to keep saved model]"
    } else {
        "Model"
    })?;
    validated_model(value, prior)
}

fn validated_model(value: String, prior: Option<&str>) -> Result<String> {
    let model = if value.is_empty() {
        prior.unwrap_or_default().to_owned()
    } else {
        value
    };
    ensure!(valid_id(&model), "Enter a valid model ID");
    Ok(model)
}

fn chat_ids(models: Vec<mercury_engine::models::Model>) -> Vec<String> {
    let mut ids = models
        .into_iter()
        .filter(|m| m.is_chat() && !m.group_only && valid_id(&m.id))
        .map(|m| m.id)
        .collect::<Vec<_>>();
    ids.sort_unstable();
    ids.dedup();
    ids
}

async fn discover(config: &Route) -> Vec<String> {
    eprintln!("  Loading available models…");
    let catalog = tokio::time::timeout(
        Duration::from_secs(12),
        mercury_engine::models::list_catalog(config.clone(), true),
    )
    .await;
    match catalog {
        Ok(Ok(rows)) => chat_ids(rows)
            .into_iter()
            .filter(|s| config.api_key.is_empty() || !s.contains(&config.api_key))
            .collect(),
        _ => Vec::new(),
    }
}

fn add_defaults(models: &mut Vec<String>, prior: Option<&str>, id: &str) {
    if id == "nous" {
        models.retain(|m| m != mercury_engine::portal::AUTO_MODEL);
        models.insert(0, mercury_engine::portal::AUTO_MODEL.into());
    }
    if let Some(account) = providers::device_accounts().find(|p| p.id == id)
        && models.is_empty()
    {
        models.push(account.default_model.into());
    }
    if let Some(saved) = prior
        && !models.iter().any(|v| v == saved)
    {
        models.insert(0, saved.into());
    }
}

fn initial_selection<'a>(mut ids: impl Iterator<Item = &'a str>, saved: Option<&str>) -> usize {
    saved
        .and_then(|id| ids.position(|value| value == id))
        .unwrap_or(0)
}

async fn model(config: &Route, prior: Option<&str>, id: &str) -> Result<Option<String>> {
    loop {
        let mut models = discover(config).await;
        let unavailable = models.is_empty();
        if unavailable {
            eprintln!("  No models returned. Check your sign-in, API key or server.");
        }
        add_defaults(&mut models, prior, id);
        let initial = initial_selection(models.iter().map(String::as_str), prior);
        let mut items = models
            .iter()
            .map(|s| (s.as_str(), "", s.as_str()))
            .collect::<Vec<_>>();
        if unavailable {
            items.push(("Retry model lookup", "", "retry"));
        }
        items.push(("Enter a model ID manually", "", "manual"));
        items.push(("Back to providers", "", "back"));
        let index = picker::choose("02   Model", &items, initial)?;
        if let Some(selected) = models.get(index) {
            return Ok(Some(selected.clone()));
        }
        match model_action(items[index].2) {
            ModelAction::Retry => continue,
            ModelAction::Back => return Ok(None),
            ModelAction::Manual => return manual(prior, ask).map(Some),
        }
    }
}

#[derive(Debug, PartialEq)]
enum ModelAction {
    Retry,
    Back,
    Manual,
}

fn model_action(action: &str) -> ModelAction {
    match action {
        "retry" => ModelAction::Retry,
        "back" => ModelAction::Back,
        _ => ModelAction::Manual,
    }
}

fn custom_env(read: impl Fn(&str) -> Option<String>) -> Option<Route> {
    let base_url = read("MERCURY_BASE_URL").filter(|url| !url.trim().is_empty())?;
    Some(Route {
        base_url,
        api_key: read("MERCURY_API_KEY").unwrap_or_default(),
        ..Default::default()
    })
}

fn custom() -> Result<(Route, bool)> {
    if let Some(config) = custom_env(|key| std::env::var(key).ok()) {
        return Ok((config, false));
    }
    eprintln!("  Use HTTPS or HTTP on localhost. Keep credentials out of the URL.");
    let base_url = ask("API base URL")?;
    ensure!(
        !mercury_engine::portal::is_portal(&base_url)
            && mercury_engine::accounts::for_base_url(&base_url).is_none(),
        "Select the matching account or API provider directly"
    );
    let api_key = picker::secret("API key, optional")?;
    Ok((
        Route {
            base_url,
            api_key,
            ..Default::default()
        },
        true,
    ))
}

fn missing_key(id: &str, read: impl FnOnce(&str) -> Option<String>) -> Option<&'static str> {
    let key = PRESETS.iter().find(|preset| preset.id == id)?.key?;
    read(key)
        .is_none_or(|value| value.trim().is_empty())
        .then_some(key)
}

async fn connect(root: &Path, id: &str, title: &str) -> Result<(Route, bool)> {
    if auth::sign_in_route(id).is_some() {
        auth::login(root, id, title).await?;
    }
    if id == "custom" {
        return custom();
    }
    if let Some(key) = missing_key(id, |name| std::env::var(name).ok()) {
        eprintln!("  {title} uses {key}. Enter it here or set it in your shell.");
        eprintln!("  Entered keys are stored only after you confirm. Esc cancels.");
        let value = picker::secret("API key")?;
        ensure!(
            !value.is_empty(),
            "A key is required for {title}. Run setup again or set {key}."
        );
        return Ok((providers::with_key(root, id, key, value)?, true));
    }
    Ok((providers::select(root, id, "catalog-discovery")?, false))
}

fn saved_endpoints(root: &Path) -> Result<Vec<(String, String)>> {
    if !root.join("providers").is_dir() {
        return Ok(Vec::new());
    }
    Ok(providers::store(root)?
        .list()?
        .into_iter()
        .filter(|e| safe_endpoint(&e.name, &e.id))
        .map(|e| (e.name, format!("saved:{}", e.id)))
        .collect())
}

fn prior_model<'a>(saved: Option<&'a (String, String)>, id: &str) -> Option<&'a str> {
    saved
        .filter(|(name, m)| name == id && valid_id(m))
        .map(|(_, m)| m.as_str())
}

#[derive(Debug, PartialEq)]
enum Billing {
    Local,
    Claude,
    Api,
}

fn billing(id: &str) -> Billing {
    match id {
        "ollama" | "lmstudio" | "llamacpp" | "vllm" => Billing::Local,
        "anthropic" => Billing::Claude,
        _ => Billing::Api,
    }
}

fn safe_endpoint(name: &str, id: &str) -> bool {
    !name.is_empty() && !name.contains(char::is_control) && !id.contains(char::is_control)
}

pub(super) async fn choose(
    root: &Path,
    saved: Option<&(String, String)>,
) -> Result<Option<Choice>> {
    let endpoints = saved_endpoints(root)?;
    let mut items = vec![("Current gateway", "Keep settings", "gateway")];
    items.extend(PRESETS.iter().map(|p| (p.title, p.hint(), p.id)));
    items.push(("Custom endpoint", "API base URL", "custom"));
    items.extend(providers::device_accounts().map(|p| (p.name, "Device sign-in", p.id)));
    items.extend(
        endpoints
            .iter()
            .map(|(name, id)| (name.as_str(), "Saved endpoint", id.as_str())),
    );
    let initial = initial_selection(
        items.iter().map(|item| item.2),
        saved.map(|(name, _)| name.as_str()),
    );
    loop {
        let index = picker::choose("01   Provider", &items, initial)?;
        if index == 0 {
            return Ok(None);
        }
        let (title, _, id) = items[index];
        match billing(id) {
            Billing::Local => {}
            Billing::Claude => eprintln!(
                "  Claude API billing is separate from Pro and Max. API usage may incur charges. Setup sends no prompts."
            ),
            Billing::Api => eprintln!("  API usage may incur charges. Setup sends no prompts."),
        }
        let (mut config, persist) = connect(root, id, title).await?;
        config.model = "catalog-discovery".to_string();
        config.validate()?;
        if persist {
            auth::storage(&root.join("providers"));
        }
        let prior = prior_model(saved, id);
        let Some(selected) = model(&config, prior, id).await? else {
            continue;
        };
        config.model = selected;
        config.validate()?;
        return Ok(Some(Choice {
            id: id.into(),
            title: title.into(),
            config,
            persist,
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn setup_highlights_saved_values_and_prompts_only_for_missing_keys() {
        let ids = ["gateway", "openai", "custom"];
        assert_eq!(initial_selection(ids.into_iter(), Some("custom")), 2);
        assert_eq!(initial_selection(ids.into_iter(), Some("gone")), 0);
        assert_eq!(initial_selection(ids.into_iter(), None), 0);
        for value in [None, Some("   ".into())] {
            assert_eq!(missing_key("openai", |_| value), Some("OPENAI_API_KEY"));
        }
        assert_eq!(
            missing_key("anthropic", |key| {
                assert_eq!(key, "ANTHROPIC_API_KEY");
                Some("fixture".into())
            }),
            None
        );
        for id in ["ollama", "custom", "saved:local"] {
            assert_eq!(
                missing_key(id, |_| panic!("unexpected credential lookup")),
                None
            );
        }
    }

    #[test]
    fn retry_and_back_do_not_prompt_for_a_manual_id() {
        assert_eq!(model_action("retry"), ModelAction::Retry);
        assert_eq!(model_action("back"), ModelAction::Back);
        assert_eq!(model_action("manual"), ModelAction::Manual);
        assert_eq!(
            manual(Some("model"), |_| Ok(String::new())).unwrap(),
            "model"
        );
        assert_eq!(billing("ollama"), Billing::Local);
        assert_eq!(billing("anthropic"), Billing::Claude);
        assert_eq!(billing("openai"), Billing::Api);
    }

    #[test]
    fn prior_models_belong_to_the_exact_route_and_need_valid_ids() {
        let saved = ("local".into(), "model".into());
        assert_eq!(prior_model(Some(&saved), "local"), Some("model"));
        assert_eq!(prior_model(Some(&saved), "other"), None);
        assert_eq!(
            prior_model(Some(&("local".into(), "sk-hidden".into())), "local"),
            None
        );
        assert_eq!(validated_model(String::new(), Some("old")).unwrap(), "old");
        assert_eq!(validated_model("new".into(), Some("old")).unwrap(), "new");
        assert!(validated_model("sk-hidden".into(), None).is_err());
        let auto = mercury_engine::portal::AUTO_MODEL;
        let mut models = vec!["other".into(), auto.to_owned()];
        add_defaults(&mut models, Some("other"), "nous");
        assert_eq!(models, [auto, "other"]);
        let account = providers::device_accounts().next().unwrap();
        let mut models = Vec::new();
        add_defaults(&mut models, Some("prior"), account.id);
        assert_eq!(models, ["prior", account.default_model]);
        let mut models = Vec::new();
        add_defaults(&mut models, None, "unknown");
        assert!(models.is_empty());
    }

    #[test]
    fn empty_and_saved_profiles_and_custom_environment_stay_distinct() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        assert!(saved_endpoints(root)?.is_empty());
        assert!(custom_env(|_| Some(" ".into())).is_none());
        let config = custom_env(|name| {
            Some(
                if name == "MERCURY_BASE_URL" {
                    "http://127.0.0.1:4321/v1"
                } else {
                    "fixture"
                }
                .into(),
            )
        })
        .unwrap();
        assert_eq!(config.api_key, "fixture");
        assert_eq!(config.base_url, "http://127.0.0.1:4321/v1");
        let mut config = config;
        config.api_key.clear();
        config.model = "local".into();
        let entry = providers::store(root)?.save(None, "Local", &config)?;
        assert_eq!(
            saved_endpoints(root)?,
            vec![("Local".into(), format!("saved:{}", entry.id))]
        );
        assert!(safe_endpoint("Local", "id"));
        for (name, id) in [("", "id"), ("bad\n", "id"), ("name", "bad\t")] {
            assert!(!safe_endpoint(name, id));
        }
        Ok(())
    }

    #[test]
    fn model_results_are_sorted_unique_safe_chat_ids() {
        let mut rows = vec![];
        for id in [
            "second",
            "first",
            "first",
            "",
            "bad\nid",
            "sk-secret",
            "two words",
            "embedding",
        ] {
            rows.push(mercury_engine::models::Model {
                id: id.into(),
                model_type: (id == "embedding").then(|| "embedding".into()),
                ..Default::default()
            });
        }
        assert_eq!(chat_ids(rows), ["first", "second"]);
    }
}
