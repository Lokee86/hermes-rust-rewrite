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
        "{platform} is an upstream Labs integration that Mercury does not support. Nothing is restored, enabled or reauthorized for it; it stays inactive."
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

// An allowlist describes membership. Order and repeated IDs do not change who can send.
fn same_setting(field: &str, left: &Yaml, right: &Yaml) -> bool {
    use std::collections::HashSet;
    match (field, left, right) {
        ("allowed_users" | "group_allowed_users", Yaml::Sequence(a), Yaml::Sequence(b)) => {
            a.iter().collect::<HashSet<_>>() == b.iter().collect::<HashSet<_>>()
        }
        _ => left == right,
    }
}

// Compare only settings for this package. Name disagreements without copying their values.
fn routing_warning(label: &str, blocks: &[&Yaml]) -> String {
    let mut differing = vec![];
    for field in [
        "account_id", "app_id", "domain", "home_channel",
        "dm_policy", "group_policy", "allowed_users", "group_allowed_users",
    ] {
        let mut values = blocks.iter()
            .filter_map(|block| setting(block, field))
            .filter(|value| !value.is_null() && !value.as_str().is_some_and(|s| s.trim().is_empty()));
        if let Some(first) = values.next() && values.any(|value| !same_setting(field, first, value)) {
            differing.push(field);
        }
    }
    if differing.is_empty() { return String::new(); }
    format!(" Resolve conflicting {label} settings ({}) in the source profile and preview again.", differing.join(", "))
}

pub(super) fn items(
    root: &Path,
    config: &Yaml,
    digests: &mut BTreeMap<String, String>,
) -> Result<Vec<PreviewItem>> {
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
                    "{label} stays inactive. Nothing is restored or enabled here. Review the {key} package and its binding in the destination profile, and reauthorize only when a compatible transport is available. No value transfers."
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
        .inspect(|bytes| {
            digests.insert("gateway.json".into(), crate::native_backup::sha256(bytes));
        })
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
        let action = if catalog {
            let routing = routing_warning(label, &blocks);
            format!(
                "{label} stays inactive. Nothing is restored or enabled here. Review the {key} catalog package and confirm the account and routing in the destination profile, and reauthorize only when a compatible transport is available. Mercury has no live adapter for it.{routing}"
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
            reason: format!("{action} Source settings in {}.", sources.join(", ")),
        });
    }
    Ok(items)
}

/// Read-only evidence about a profile's catalog package, independent of any
/// account, connection or sign-in state.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MessagingPackageStatus {
    CatalogError,
    Unavailable,
    AmbiguousCatalog,
    IndexError,
    Missing,
    DuplicateInstall,
    Unverified,
    Enabled,
    Disabled,
}

impl MessagingPackageStatus {
    /// Only the three catalog integrations have package evidence. In particular,
    /// Labs identifiers and arbitrary plugin names must never trigger a lookup.
    pub fn package_key(id: &str) -> Option<&'static str> {
        CATALOG.into_iter().map(|(key, ..)| key).find(|key| keys(key).any(|alias| alias == id))
    }

    /// This can hash the installed checkout. Call from a worker when rendering a UI.
    pub fn inspect(root: &Path, id: &str) -> Option<Self> {
        Self::inspect_with_version(root, id).map(|(status, _)| status)
    }

    /// Return the enabled version from the same index snapshot used for verification.
    pub fn inspect_with_version(root: &Path, id: &str) -> Option<(Self, Option<String>)> {
        let key = Self::package_key(id)?;
        let catalog = plugins::updates::catalog_for_review(root);
        let installed = plugins::installed(root);
        let status = package_status(root, key, &catalog, &installed);
        let version = match (&status, installed) {
            (Self::Enabled, Ok(packages)) => {
                packages.into_iter().find(|p| p.name == key).map(|p| p.version)
            }
            _ => None,
        };
        Some((status, version))
    }

    fn import_note(self) -> &'static str {
        match self {
            Self::CatalogError => "Cannot verify catalog withdrawals or pins. Repair the catalog cache or update record before review; nothing is restored or reauthorized until then.",
            Self::Unavailable => "Package unavailable in this profile's catalog. Nothing can be restored, enabled or reauthorized.",
            Self::AmbiguousCatalog => "Multiple catalog entries for this package. Refresh the catalog before review; nothing is restored, enabled or reauthorized.",
            Self::IndexError => "Cannot verify the installed package index. Repair it before review; nothing is restored or reauthorized.",
            Self::Missing => "Package not installed in this profile. Nothing is restored or enabled; install the package and review it before reauthorizing.",
            Self::DuplicateInstall => "Multiple installation records for this package. Repair the index before review; nothing is restored, enabled or reauthorized.",
            Self::Unverified => "Package unavailable for use. Check the catalog pin, provenance and profile policy before reauthorizing; nothing is restored or enabled.",
            Self::Enabled => "Reviewed package already enabled. No messaging connection was restored or can deliver until a compatible transport is authorized.",
            Self::Disabled => "Reviewed package installed and disabled. It stays disabled; nothing is restored or enabled here, and reauthorizing requires a compatible transport after review.",
        }
    }
}

fn package_status(
    root: &Path,
    key: &str,
    catalog: &Result<Vec<plugins::updates::Row>>,
    installed: &Result<Vec<plugins::Installed>>,
) -> MessagingPackageStatus {
    use MessagingPackageStatus as Status;
    let Ok(entries) = catalog else {
        return Status::CatalogError;
    };
    let mut rows = entries.iter().filter(|entry| entry.name == key);
    let first = rows.next();
    if rows.next().is_some() {
        return Status::AmbiguousCatalog;
    }
    let Some(source) = first
        .filter(|entry| entry.category == "platform")
        .and_then(|entry| PluginSource::from_catalog(&entry.entry).ok())
    else {
        return Status::Unavailable;
    };
    let Ok(packages) = installed else {
        return Status::IndexError;
    };
    let mut matching = packages.iter().filter(|p| p.name == key);
    let Some(package) = matching.next() else {
        return Status::Missing;
    };
    if matching.next().is_some() {
        return Status::DuplicateInstall;
    }
    if package.provenance.as_ref().map(|v| &v.source) != Some(&source)
        || plugins::provenance_status(root, package).state != ProvenanceState::Trusted
    {
        return Status::Unverified;
    }
    if package.enabled { Status::Enabled } else { Status::Disabled }
}

#[cfg(test)]
mod tests {
    use super::*;
    use MessagingPackageStatus as Package;

    #[test]
    fn package_review_is_limited_to_supported_catalog_keys_and_aliases() {
        let dir = tempfile::tempdir().unwrap();
        for (id, key) in [("lark", "feishu"), ("feishu", "feishu"), ("weixin", "weixin"), ("qqbot", "qqbot")] {
            assert_eq!(Package::package_key(id), Some(key));
            assert_eq!(Package::inspect(dir.path(), id), Some(Package::Missing));
        }
        for id in ["dingtalk", "wecom", "wecom_callback", "yuanbao", "telegram", "../feishu", ""] {
            assert_eq!(Package::inspect(dir.path(), id), None);
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn package_review_never_chooses_between_catalog_pins_by_position() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let rows = plugins::updates::catalog(root);
        let qq = rows.iter().find(|row| row.name == "qqbot").unwrap();
        let other = rows.iter().find(|row| row.name == "weixin").unwrap();
        let mut conflict = qq.clone();
        conflict.entry.sha = "a".repeat(40);
        let inspect = |rows| package_status(root, "qqbot", &Ok(rows), &Ok(vec![]));
        assert_eq!(inspect(vec![qq.clone(), conflict.clone()]), Package::AmbiguousCatalog);
        assert_eq!(inspect(vec![conflict, qq.clone()]), Package::AmbiguousCatalog);
        assert_eq!(inspect(vec![other.clone(), qq.clone(), other.clone()]), Package::Missing);
        let mut wrong_category = qq.clone();
        wrong_category.category = "tools".into();
        assert_eq!(inspect(vec![wrong_category]), Package::Unavailable);
    }

    #[test]
    fn package_review_notes_tell_the_operator_what_can_be_restored_enabled_or_reauthorized() {
        for (status, expected) in [
            (Package::CatalogError, "nothing is restored or reauthorized until then"),
            (Package::Unavailable, "Nothing can be restored, enabled or reauthorized"),
            (Package::AmbiguousCatalog, "nothing is restored, enabled or reauthorized"),
            (Package::IndexError, "nothing is restored or reauthorized"),
            (Package::Missing, "Nothing is restored or enabled; install the package"),
            (Package::DuplicateInstall, "nothing is restored, enabled or reauthorized"),
            (Package::Unverified, "nothing is restored or enabled"),
            (Package::Enabled, "No messaging connection was restored or can deliver"),
            (
                Package::Disabled,
                "nothing is restored or enabled here, and reauthorizing requires a compatible transport",
            ),
        ] {
            let note = status.import_note();
            assert!(note.contains(expected), "{status:?}: {note}");
        }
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
            row.reason.push_str(status.import_note());
        }
        pending.push(row);
    }
}
