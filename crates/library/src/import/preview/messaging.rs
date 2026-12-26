//! Inventory platform bindings without loading source plugins or copying credentials.
use super::*;
use mercury_engine::plugins::{self, PluginSource, ProvenanceState};
use serde_yaml::Value as Yaml;

const CATALOG: [(&str, &str, &[&str]); 3] = [
    ("feishu", "Feishu/Lark", &["FEISHU_", "LARK_"]),
    ("weixin", "Weixin", &["WEIXIN_"]),
    ("qqbot", "QQ Bot", &["QQ_", "QQBOT_"]),
];

const LABS: [(&str, &str, &str); 4] = [
    ("dingtalk", "DingTalk", "DINGTALK_"),
    ("wecom", "WeCom", "WECOM_"),
    ("wecom_callback", "WeCom", "WECOM_CALLBACK_"),
    ("yuanbao", "Yuanbao", "YUANBAO_"),
];

fn labs_reason(platform: &str) -> String {
    format!(
        "{platform} is an upstream Labs integration that Mercury does not support. It stays inactive."
    )
}

fn keys(key: &str) -> impl Iterator<Item = &str> {
    std::iter::once(key).chain((key == "feishu").then_some("lark"))
}

fn package_names(name: &str) -> [String; 3] {
    [name.to_owned(), format!("platforms/{name}"), format!("{name}-platform")]
}

pub(super) fn installed_dirs(root: &Path) -> BTreeSet<String> {
    let dir = root.join("plugins");
    if !fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
        return BTreeSet::new();
    }
    let nested = fs::symlink_metadata(dir.join("platforms")).is_ok_and(|m| m.is_dir());
    CATALOG
        .iter()
        .map(|p| p.0)
        .chain(LABS.iter().map(|p| p.0))
        .flat_map(keys)
        .flat_map(package_names)
        .filter(|name| nested || !name.starts_with("platforms/"))
        .filter(|name| fs::symlink_metadata(dir.join(name)).is_ok_and(|m| m.is_dir()))
        .collect()
}

fn package_sources(key: &str, config: &Yaml, installed: &BTreeSet<String>) -> Vec<String> {
    let aliases: Vec<_> = keys(key).flat_map(package_names).collect();
    let mut sources: Vec<_> = aliases.iter().filter(|name| installed.contains(*name))
        .map(|name| format!("plugins/{name}")).collect();
    let mut listed = false;
    for list in ["enabled", "disabled"] {
        let Some(names) = config["plugins"][list].as_sequence() else { continue };
        // Report only recognized package names, once each and in stable alias order.
        let matches: Vec<_> = aliases.iter()
            .filter(|alias| names.iter().any(|v| v == *alias))
            .map(String::as_str)
            .collect();
        if !matches.is_empty() {
            sources.push(format!("plugins.{list} ({})", matches.join(", ")));
            if listed {
                sources.push("conflicting enabled and disabled entries".to_owned());
            }
            listed = true;
        }
    }
    sources
}

fn setting<'a>(block: &'a Yaml, field: &str) -> Option<&'a Yaml> {
    block.get(field).or_else(|| block["extra"].get(field))
}

// Feishu and Lark share one package. Compare source settings in memory so
// the single review row can name disagreements without exposing their values.
fn routing_warning(key: &str, blocks: &[&Yaml]) -> String {
    if key != "feishu" { return String::new(); }
    let mut differing = vec![];
    for field in ["account_id", "app_id", "domain", "home_channel"] {
        let mut values = blocks.iter()
            .filter_map(|block| setting(block, field))
            .filter(|value| !value.is_null() && !value.as_str().is_some_and(|s| s.trim().is_empty()));
        if let Some(first) = values.next() && values.any(|value| value != first) {
            differing.push(field);
        }
    }
    if differing.is_empty() { return String::new(); }
    format!(" Resolve conflicting Feishu/Lark settings ({}) in the source profile and preview again.", differing.join(", "))
}

pub(super) fn items(root: &Path, config: &Yaml) -> Result<Vec<PreviewItem>> {
    let mut items = vec![];
    let mut present = BTreeSet::new();
    for name in env_keys(&root.join(".env"))? {
        let (disposition, reason) = if let Some(&(key, label, _)) = LABS
            .iter()
            .rev()
            .find(|(_, _, prefix)| name.starts_with(prefix))
        {
            present.insert(key);
            (Disposition::Skip, labs_reason(label))
        } else if let Some(&(key, label, _)) = CATALOG
            .iter()
            .find(|(_, _, prefixes)| prefixes.iter().any(|prefix| name.starts_with(prefix)))
        {
            present.insert(key);
            (
                Disposition::SignIn,
                format!(
                    "{label} stays inactive. Review the {key} package and its binding before reauthorizing in this profile. No value transfers."
                ),
            )
        } else {
            (
                Disposition::SignIn,
                "The preview never reads secret values. Add this secret to the Mercury profile."
                    .into(),
            )
        };
        items.push(PreviewItem {
            folders: vec![],
            workspace: None,
            kind: PreviewKind::Credential,
            origin: format!("upstream:secret:{name}"),
            label: name,
            disposition,
            destination: None,
            reason,
        });
    }
    let legacy = match read_small(&root.join("gateway.json"))?
        .map(|bytes| serde_json::from_slice::<Yaml>(&bytes))
        .transpose()
    {
        Ok(None) => Yaml::Null,
        Ok(Some(value)) if value.is_mapping() && value.get("platforms").is_none_or(Yaml::is_mapping) => value,
        Ok(Some(_)) | Err(_) => {
            items.push(PreviewItem {
                folders: vec![], workspace: None, kind: PreviewKind::Other,
                origin: "upstream:file:gateway.json".into(), label: "gateway.json".into(),
                disposition: Disposition::Skip, destination: None,
                reason: "Cannot read the legacy messaging configuration. Correct gateway.json and preview again.".into(),
            });
            Yaml::Null
        }
    };
    let installed = installed_dirs(root);
    let platforms = CATALOG
        .iter()
        .map(|&(key, label, _)| (key, label, true))
        .chain(LABS.iter().map(|&(key, label, _)| (key, label, false)));
    for (key, label, catalog) in platforms {
        let mut sources = vec![];
        let mut blocks = vec![];
        if present.contains(key) {
            sources.push(".env".to_owned());
        }
        sources.extend(package_sources(key, config, &installed));
        for name in keys(key) {
            // Never echo arbitrary source values, including account or channel IDs.
            for (path, block) in [
                ("gateway.json platforms", &legacy["platforms"][name]),
                ("gateway.platforms", &config["gateway"]["platforms"][name]),
                ("platforms", &config["platforms"][name]),
                ("gateway", &config["gateway"][name]),
            ] {
                if block.is_null() {
                    continue;
                }
                blocks.push(block);
                let mut fields = vec![];
                if let Some(on) = block["enabled"].as_bool() {
                    fields.push(if on { "enabled" } else { "disabled" }.to_owned());
                }
                for field in [
                    "home_channel",
                    "allowed_users",
                    "group_allowed_users",
                    "dm_policy",
                    "group_policy",
                    "account_id",
                    "app_id",
                    "domain",
                ] {
                    let Some(value) = setting(block, field) else {
                        continue;
                    };
                    fields.push(match (field, value) {
                        ("dm_policy" | "group_policy", Yaml::String(policy))
                            if matches!(
                                policy.as_str(),
                                "allowlist" | "open" | "disabled" | "pairing"
                            ) =>
                        {
                            format!("{field}={policy}")
                        }
                        ("allowed_users" | "group_allowed_users", Yaml::Sequence(ids)) => {
                            format!("{field} count={}", ids.len())
                        }
                        _ => field.to_owned(),
                    });
                }
                let mut source = format!("{path}.{name}");
                if !fields.is_empty() {
                    source.push_str(&format!(" ({})", fields.join(", ")));
                }
                sources.push(source);
            }
        }
        if sources.is_empty() {
            continue;
        }
        let routing = routing_warning(key, &blocks);
        let action = if catalog {
            format!(
                "{label} stays inactive. Review the {key} catalog package and confirm the account and routing before reauthorizing in this profile. Mercury has no live adapter for it."
            )
        } else {
            labs_reason(label)
        };
        items.push(PreviewItem {
            folders: vec![],
            workspace: None,
            kind: PreviewKind::Settings,
            origin: format!("upstream:platform:{key}"),
            label: format!("platforms.{key}"),
            disposition: Disposition::Skip,
            destination: None,
            reason: format!("{action}{routing} Source settings in {}.", sources.join(", ")),
        });
    }
    Ok(items)
}

fn package_status(
    root: &Path,
    key: &str,
    catalog: &Result<Vec<plugins::updates::Row>>,
    installed: &Result<Vec<plugins::Installed>>,
) -> &'static str {
    let Ok(entries) = catalog else {
        return "Cannot verify catalog withdrawals. Repair the update record before review.";
    };
    let Some(source) = entries
        .iter()
        .find(|entry| entry.name == key && entry.category == "platform")
        .and_then(|entry| PluginSource::from_catalog(&entry.entry).ok())
    else {
        return "Package unavailable in this profile's catalog.";
    };
    let Ok(packages) = installed else {
        return "Cannot verify the installed package index. Repair it before review.";
    };
    let mut matching = packages.iter().filter(|p| p.name == key);
    let Some(package) = matching.next() else {
        return "Package not installed in this profile.";
    };
    if matching.next().is_some() {
        return "Multiple installation records for this package. Repair the index before review.";
    }
    if package.provenance.as_ref().map(|v| &v.source) != Some(&source)
        || plugins::provenance_status(root, package).state != ProvenanceState::Trusted
    {
        return "Package unavailable for use. Check the catalog pin, provenance and profile policy.";
    }
    if package.enabled {
        "Reviewed package already enabled. No messaging connection was restored."
    } else {
        "Reviewed package installed and disabled. It stays disabled."
    }
}

/// Only the applying library knows the destination profile. Inspect its own
/// installed package and policy without installing, enabling or invoking it.
pub(in crate::import) fn report(
    root: &Path,
    preview: &ImportPreview,
    pending: &mut Vec<PreviewItem>,
) {
    let mut catalog = None;
    let mut installed = None;
    for item in &preview.items {
        if item.origin == "upstream:file:gateway.json" {
            pending.push(item.clone());
            continue;
        }
        let Some(key) = item.origin.strip_prefix("upstream:platform:") else {
            continue;
        };
        let mut row = item.clone();
        if CATALOG.iter().any(|p| p.0 == key) {
            let entries = catalog.get_or_insert_with(|| plugins::updates::catalog_for_review(root));
            let index = installed.get_or_insert_with(|| plugins::installed(root));
            let status = package_status(root, key, entries, index);
            row.reason.push(' ');
            row.reason.push_str(status);
        }
        pending.push(row);
    }
}
