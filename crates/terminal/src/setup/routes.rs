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

fn manual(prior: Option<&str>) -> Result<String> {
    eprintln!("  Enter a model ID only. Never paste a key here.");
    let value = ask(if prior.is_some() {
        "Model [Enter to keep saved model]"
    } else {
        "Model"
    })?;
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

async fn model(config: &Route, prior: Option<&str>, id: &str) -> Result<Option<String>> {
    loop {
        let mut models = discover(config).await;
        let unavailable = models.is_empty();
        if unavailable {
            eprintln!("  No models returned. Check your sign-in, API key or server.");
        }
        add_defaults(&mut models, prior, id);
        let initial = models
            .iter()
            .position(|m| Some(m.as_str()) == prior)
            .unwrap_or(0);
        let mut items = models
            .iter()
            .map(|s| (s.as_str(), "", s.as_str()))
            .collect::<Vec<_>>();
        if unavailable {
            items.push(("Retry model lookup", "", "retry"));
        }
        items.push(("Enter a model ID manually", "", "manual"));
        items.push(("Back to providers", "", "back"));
        let index = picker::choose("03   Model", &items, initial)?;
        if let Some(selected) = models.get(index) {
            return Ok(Some(selected.clone()));
        }
        match items[index].2 {
            "retry" => continue,
            "back" => return Ok(None),
            _ => return manual(prior).map(Some),
        }
    }
}

fn custom() -> Result<(Route, bool)> {
    let base = std::env::var("MERCURY_BASE_URL")
        .ok()
        .filter(|url| !url.trim().is_empty());
    if let Some(base_url) = base {
        return Ok((
            Route {
                base_url,
                api_key: std::env::var("MERCURY_API_KEY").unwrap_or_default(),
                ..Default::default()
            },
            false,
        ));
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

async fn connect(root: &Path, id: &str, title: &str) -> Result<(Route, bool)> {
    if id == "nous" || providers::device_accounts().any(|a| a.id == id) {
        auth::login(root, id, title).await?;
    }
    if id == "custom" {
        return custom();
    }
    let key = PRESETS.iter().find(|p| p.id == id).and_then(|p| p.key);
    if let Some(key) = key
        && !std::env::var(key).is_ok_and(|v| !v.trim().is_empty())
    {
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
        .filter(|e| {
            !e.name.is_empty()
                && !e.name.contains(char::is_control)
                && !e.id.contains(char::is_control)
        })
        .map(|e| (e.name, format!("saved:{}", e.id)))
        .collect())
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
    let initial = saved
        .and_then(|(name, _)| items.iter().position(|item| item.2 == name))
        .unwrap_or(0);
    loop {
        let index = picker::choose("02   Provider", &items, initial)?;
        if index == 0 {
            return Ok(None);
        }
        let (title, _, id) = items[index];
        if id == "anthropic" {
            eprintln!("  Claude API billing is separate from Pro and Max.");
        }
        if !matches!(id, "ollama" | "lmstudio" | "llamacpp" | "vllm") {
            eprintln!("  API usage may incur charges. Setup sends no prompts.");
        }
        let (mut config, persist) = connect(root, id, title).await?;
        config.model = "catalog-discovery".to_string();
        config.validate()?;
        if persist {
            auth::storage(&root.join("providers"));
        }
        let prior = saved
            .filter(|(name, m)| name == id && valid_id(m))
            .map(|(_, m)| m.as_str());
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
