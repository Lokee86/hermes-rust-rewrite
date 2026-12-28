//! Private named endpoint credentials. A credential is only returned to its
//! exact canonical endpoint scope, never copied when a URL or host changes.
use crate::{Config, ProviderKind, models::NativeRoute};
use anyhow::{Context, Result, ensure};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

/// How long to wait for another holder of the credentials lock.
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EndpointProfile {
    pub id: String,
    pub name: String,
    pub base_url: String,
    pub model: String,
    pub has_key: bool,
    #[serde(default, skip_serializing_if = "ProviderKind::is_auto")]
    pub kind: ProviderKind,
    /// The native protocol last chosen for this endpoint's model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    /// The complete native route saved with this endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native: Option<NativeRoute>,
}
#[derive(Serialize, Deserialize)]
struct Record {
    id: String,
    name: String,
    base_url: String,
    model: String,
    scope: String,
    api_key: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pool_rejected: bool,
    #[serde(default, skip_serializing_if = "ProviderKind::is_auto")]
    kind: ProviderKind,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    cliproxyapi: String,
    /// Older records stored only the protocol. Read it as a route and rewrite it as `native`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    protocol: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    native: Option<NativeRoute>,
}

impl Record {
    fn native_route(&self) -> Option<NativeRoute> {
        self.native.clone().or_else(|| {
            self.protocol.clone().map(|protocol| NativeRoute {
                protocol: Some(protocol),
                ..Default::default()
            })
        })
    }
}

#[derive(Serialize, Deserialize, Default)]
struct Document {
    #[serde(default)]
    endpoints: Vec<Record>,
}
#[derive(Clone)]
pub struct EndpointStore {
    dir: PathBuf,
    profile: Option<PathBuf>,
}

/// A single profile's endpoint records and provider-module output for one
/// lookup. Names, routes and keys must come from the same observation.
pub struct EndpointSnapshot {
    saved: Document,
    configured: Vec<crate::models::ConfiguredEndpoint>,
}

impl EndpointSnapshot {
    pub fn profiles(&self) -> Vec<EndpointProfile> {
        let mut endpoints: Vec<_> = self.saved.endpoints.iter().map(public).collect();
        for entry in &self.configured {
            if !endpoints.iter().any(|profile| profile.id == entry.id) {
                endpoints.push(EndpointProfile {
                    id: entry.id.clone(), name: entry.name.clone(), base_url: entry.config.base_url.clone(),
                    model: entry.config.model.clone(), has_key: !entry.config.api_key.is_empty(),
                    kind: entry.config.kind, protocol: None, native: None,
                });
            }
        }
        endpoints
    }

    /// Decrypt just the selected record. A native entry, even a cleared one,
    /// shadows a module entry with the same ID.
    pub fn config(&self, id: &str) -> Result<Config> {
        if let Some(record) = self.saved.endpoints.iter().find(|record| record.id == id) {
            return record.config();
        }
        self.configured.iter().find(|entry| entry.id == id)
            .map(|entry| entry.config.clone()).context("Saved endpoint no longer exists")
    }
}

impl Record {
    fn config(&self) -> Result<Config> {
        ensure!(
            scope_for(&self.base_url, self.kind)? == self.scope,
            "Saved credential scope does not match its endpoint"
        );
        Ok(Config {
            base_url: self.base_url.clone(),
            model: self.model.clone(),
            api_key: crate::secret::unseal(&self.api_key)?,
            kind: self.kind,
            commandcode_env_zdr: None,
            cliproxyapi: if self.cliproxyapi.is_empty() {
                None
            } else {
                let json = crate::secret::unseal(&self.cliproxyapi)?;
                Some(std::sync::Arc::new(serde_json::from_str(&json)
                    .context("Saved CLIProxyAPI settings could not be read")?))
            },
        })
    }
}

pub fn scope(base: &str) -> Result<String> {
    scope_for(base, ProviderKind::Auto)
}

pub fn scope_for(base: &str, kind: ProviderKind) -> Result<String> {
    let mut url = Config { base_url: base.into(), kind, ..Default::default() }.validated_base_url()?;
    let path = url.path().trim_end_matches('/').to_owned();
    url.set_path(&path);
    Ok(url.to_string().trim_end_matches('/').to_owned())
}
impl EndpointStore {
    pub fn open(dir: &Path) -> Result<Self> {
        fs::create_dir_all(dir)?;
        ensure!(
            !fs::symlink_metadata(dir)?.file_type().is_symlink(),
            "Provider credential directory must not be a link"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        }
        // Canonicalization would turn a bare "providers" path into an
        // implicit profile binding to the process working directory.
        let canonical = dir.canonicalize()?;
        let profile = dir.parent().filter(|home| !home.as_os_str().is_empty())
            .and_then(|_| canonical.parent()).map(Path::to_owned);
        Ok(Self { dir: canonical, profile })
    }
    pub fn list(&self) -> Result<Vec<EndpointProfile>> {
        Ok(self.snapshot()?.profiles())
    }

    pub fn snapshot(&self) -> Result<EndpointSnapshot> {
        let _guard = self.lock()?;
        let mut doc = self.read()?;
        // Protect keys saved by versions that stored them as text.
        let mut changed = false;
        for record in doc.endpoints.iter_mut().filter(|record| !crate::secret::is_sealed(&record.api_key)) {
            let sealed = crate::secret::seal(&self.dir, &record.api_key)?;
            changed |= sealed != record.api_key;
            record.api_key = sealed;
        }
        if changed {
            self.write(&doc)?;
        }
        // Provider modules run outside the native file lock and only for the
        // directory bound to this store. Never consult a default profile here.
        drop(_guard);
        Ok(EndpointSnapshot { saved: doc, configured: self.configured() })
    }

    fn configured(&self) -> Vec<crate::models::ConfiguredEndpoint> {
        self.profile.as_deref().map_or_else(Vec::new, crate::models::configured_cliproxyapi)
    }

    pub fn config(&self, id: &str) -> Result<Config> {
        let guard = self.lock()?;
        let doc = self.read()?;
        if let Some(record) = doc.endpoints.iter().find(|record| record.id == id) {
            return record.config();
        }
        drop(guard);
        self.configured().into_iter().find(|entry| entry.id == id)
            .map(|entry| entry.config).context("Saved endpoint no longer exists")
    }
    /// Pool diagnostics reach chat. Never include a store path, key or endpoint name.
    pub(crate) fn pool_config(&self, id: &str) -> Result<Config, &'static str> {
        let _guard = self.lock().map_err(|_| "endpoint store unavailable")?;
        let doc = self.read().map_err(|_| "endpoint store unreadable")?;
        let record = doc.endpoints.iter().find(|record| record.id == id)
            .ok_or("saved endpoint missing")?;
        if record.pool_rejected {
            return Err("saved key rejected, replace it");
        }
        if record.kind != ProviderKind::Auto
            || !scope_for(&record.base_url, record.kind).is_ok_and(|scope| scope == record.scope)
        {
            return Err("saved endpoint scope unavailable");
        }
        let api_key = crate::secret::unseal(&record.api_key).map_err(|_| "saved key unreadable")?;
        if api_key.is_empty() {
            return Err("no saved key");
        }
        Ok(Config {
            base_url: record.scope.clone(),
            model: record.model.clone(),
            api_key,
            ..Default::default()
        })
    }

    /// Quarantine only the exact key that failed. A late rejection must
    /// never disable a replacement saved while the request was in flight.
    pub(crate) fn reject_pool_key(&self, failed: &Config) -> Result<()> {
        let _guard = self.lock()?;
        let mut doc = self.read()?;
        let mut changed = false;
        for record in &mut doc.endpoints {
            if record.scope == failed.base_url && record.kind == failed.kind
                && crate::secret::unseal(&record.api_key)? == failed.api_key
            {
                // Two saved names can refer to the same revoked account.
                record.pool_rejected = true;
                changed = true;
            }
        }
        if changed {
            self.write(&doc)?;
        }
        Ok(())
    }

    /// Resolve a saved endpoint, a legacy pool/group profile name, or an explicit endpoint/group.
    pub fn model_route(&self, name: &str) -> Result<(String, Config, Option<String>)> {
        if let Some(explicit) = name.strip_prefix("endpoint:") {
            let (id, group) = explicit.split_once(':')
                .map_or((explicit, None), |(id, group)| (id, Some(group)));
            ensure!(group.is_none_or(crate::cliproxyapi::valid_group), "Invalid CLIProxyAPI group");
            let config = self.config(id)?;
            ensure!(group.is_none() || config.kind == ProviderKind::CliProxyApi, "The endpoint has no provider groups");
            return Ok((id.to_owned(), config, group.map(str::to_owned)));
        }

        let snapshot = self.snapshot()?;
        let mut profiles = snapshot.profiles();
        profiles.sort_by_key(|profile| std::cmp::Reverse(profile.id.len()));
        let mut known = None;
        let mut dynamic = None;
        for profile in profiles {
            let group = if profile.id == name {
                None
            } else if profile.kind == ProviderKind::CliProxyApi {
                let Some(group) = name.strip_prefix(&profile.id).and_then(|tail| tail.strip_prefix('-'))
                    .filter(|group| crate::cliproxyapi::valid_group(group))
                else { continue; };
                Some(group)
            } else {
                continue;
            };
            let config = snapshot.config(&profile.id)?;
            let recognized = group.is_none_or(|group| {
                config.cliproxyapi.as_deref().is_some_and(|settings| settings.groups.contains_key(group))
                    || crate::models::cached_catalog(&config).is_some_and(|models| {
                        models.iter().any(|model| model.provider_groups.iter().any(|id| id == group))
                    })
            });
            let route = (profile.id, config, group.map(str::to_owned));
            if recognized {
                ensure!(known.is_none(),
                    "That CLIProxyAPI provider name is ambiguous. Select the endpoint and group separately.");
                known = Some(route);
            } else if dynamic.is_none() {
                dynamic = Some(route);
            }
        }
        known.or(dynamic).context("Saved endpoint no longer exists")
    }

    pub fn credential(&self, base: &str) -> Result<Option<String>> {
        let wanted = scope(base)?;
        let _guard = self.lock()?;
        self.read()?
            .endpoints
            .into_iter()
            .find(|record| {
                !record.kind.is_plugin() && record.scope == wanted && scope(&record.base_url).is_ok_and(|s| s == wanted)
            })
            .map(|record| crate::secret::unseal(&record.api_key))
            .transpose()
    }
    pub fn save(&self, id: Option<&str>, name: &str, config: &Config) -> Result<EndpointProfile> {
        self.save_inner(id, name, config, None)
    }

    /// Replace a provider and its native route in the same file commit.
    /// An empty route explicitly clears the previous model's protocol.
    pub fn save_with_route(&self, id: &str, name: &str, config: &Config, route: &NativeRoute) -> Result<EndpointProfile> {
        route.validate()?;
        self.save_inner(Some(id), name, config, Some(route))
    }

    fn save_inner(&self, id: Option<&str>, name: &str, config: &Config, route: Option<&NativeRoute>) -> Result<EndpointProfile> {
        config.validate()?;
        ensure!(
            !crate::portal::is_portal(&config.base_url),
            "Nous OAuth tokens are managed by account sign-in, not saved as endpoint API keys"
        );
        ensure!(
            !name.trim().is_empty() && name.len() <= 128,
            "Enter an endpoint name up to 128 characters"
        );
        let scope = scope_for(&config.base_url, config.kind)?;
        let _guard = self.lock()?;
        let mut doc = self.read()?;
        let id = id.map(str::to_owned).unwrap_or_else(|| {
            format!(
                "endpoint-{}",
                chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
            )
        });
        if !doc.endpoints.iter().any(|record| record.id == id)
            && let Some(entry) = self.configured().into_iter().find(|entry| entry.id == id)
        {
            // config.yaml owns the instance. Choosing one of its models is not an edit: the caller
            // keeps that choice with its own preferences, so nothing is written here.
            ensure!(
                entry.name == name.trim()
                    && entry.config.kind == config.kind
                    && scope_for(&entry.config.base_url, entry.config.kind)? == scope
                    && entry.config.api_key.trim() == config.api_key.trim()
                    && entry.config.cliproxyapi == config.cliproxyapi,
                "Edit this CLIProxyAPI instance in config.yaml",
            );
            return Ok(EndpointProfile {
                id, name: entry.name, base_url: scope, model: config.model.trim().into(),
                has_key: !entry.config.api_key.is_empty(), kind: entry.config.kind,
                protocol: None, native: None,
            });
        }
        let record = Record {
            id: id.clone(),
            name: name.trim().into(),
            base_url: scope.clone(),
            model: config.model.trim().into(),
            pool_rejected: doc.endpoints.iter().any(|old| old.pool_rejected && old.scope == scope
                && old.kind == config.kind && crate::secret::unseal(&old.api_key).is_ok_and(|key| key == config.api_key.trim())),
            scope,
            api_key: crate::secret::seal(&self.dir, config.api_key.trim())?,
            kind: config.kind,
            cliproxyapi: match (config.kind, &config.cliproxyapi) {
                (ProviderKind::CliProxyApi, Some(settings)) =>
                    crate::secret::seal(&self.dir, &serde_json::to_string(settings.as_ref())?)?,
                _ => String::new(),
            },
            protocol: None,
            native: match route {
                Some(route) => (!route.is_empty()).then(|| route.clone()),
                None => doc.endpoints.iter().find(|record| record.id == id)
                    .and_then(Record::native_route),
            },
        };
        let result = public(&record);
        if let Some(index) = doc.endpoints.iter().position(|existing| existing.id == id) {
            doc.endpoints[index] = record;
        } else {
            ensure!(doc.endpoints.len() < 64, "Saved endpoint limit reached");
            doc.endpoints.push(record);
        }
        self.write(&doc)?;
        Ok(result)
    }
    /// Store the native protocol chosen for this endpoint's selected model.
    pub fn set_protocol(&self, id: &str, protocol: Option<&str>) -> Result<()> {
        let route = protocol.map(|protocol| NativeRoute {
            protocol: Some(protocol.to_owned()),
            ..Default::default()
        });
        self.set_route(id, route.as_ref())
    }
    /// Store the complete native route for this endpoint's selected model.
    pub fn set_route(&self, id: &str, route: Option<&NativeRoute>) -> Result<()> {
        if let Some(route) = route {
            route.validate()?;
        }
        let _guard = self.lock()?;
        let mut doc = self.read()?;
        let Some(record) = doc.endpoints.iter_mut().find(|record| record.id == id) else {
            return Ok(());
        };
        record.protocol = None;
        record.native = route.filter(|route| !route.is_empty()).cloned();
        self.write(&doc)
    }
    /// The native route saved with this endpoint, if any.
    pub fn native_route(&self, id: &str) -> Result<Option<NativeRoute>> {
        let _guard = self.lock()?;
        Ok(self.read()?.endpoints.iter().find(|record| record.id == id)
            .and_then(Record::native_route))
    }

    /// The native route saved for the endpoint and model this config names. Used by callers
    /// that have a provider config but not the desktop's per-model options.
    pub fn native_route_for_config(&self, config: &Config) -> Result<Option<NativeRoute>> {
        let Ok(scope) = scope_for(&config.base_url, config.kind) else {
            return Ok(None);
        };
        let model = if config.kind.is_opencode_go() {
            crate::provider::opencode_go_model_id(&config.model)
        } else {
            config.model.trim()
        };
        let _guard = self.lock()?;
        Ok(self.read()?.endpoints.iter()
            .find(|record| record.kind == config.kind && record.model == model
                && record.scope == scope)
            .and_then(Record::native_route))
    }
    /// Clear one endpoint's saved key, keeping its route fields. Returns
    /// whether a key was held. Unlike `save`, an empty result is the point,
    /// so no provider validation runs on the cleared config.
    pub fn clear_credential(&self, id: &str) -> Result<bool> {
        let _guard = self.lock()?;
        let mut doc = self.read()?;
        let Some(record) = doc.endpoints.iter_mut().find(|record| record.id == id) else {
            return Ok(false);
        };
        if record.api_key.trim().is_empty() {
            return Ok(false);
        }
        record.api_key = crate::secret::seal(&self.dir, "")?;
        self.write(&doc)?;
        Ok(true)
    }
    /// Persist an explicit cleared record for `id`, creating one from
    /// `config` when none exists yet. A boot that loaded its key from the
    /// environment has no record to clear, so without this the environment
    /// key would resurrect on the next start; the cleared record (empty
    /// key, endpoint fields kept) is what suppresses that fallback. Like
    /// `clear_credential`, no provider validation runs on the empty key,
    /// but the portal refusal stands: OAuth tokens are managed by
    /// account sign-in, never saved here in any form.
    pub fn save_cleared(&self, id: &str, name: &str, config: &Config) -> Result<EndpointProfile> {
        ensure!(
            !crate::portal::is_portal(&config.base_url),
            "Nous OAuth tokens are managed by account sign-in, not saved as endpoint API keys"
        );
        ensure!(
            !name.trim().is_empty() && name.len() <= 128,
            "Enter an endpoint name up to 128 characters"
        );
        let scope = scope_for(&config.base_url, config.kind)?;
        let _guard = self.lock()?;
        let mut doc = self.read()?;
        if let Some(record) = doc.endpoints.iter_mut().find(|record| record.id == id) {
            record.api_key = crate::secret::seal(&self.dir, "")?;
            record.pool_rejected = false;
            let result = public(record);
            self.write(&doc)?;
            return Ok(result);
        }
        ensure!(
            !self.configured().iter().any(|entry| entry.id == id),
            "Edit this CLIProxyAPI instance in config.yaml",
        );
        ensure!(doc.endpoints.len() < 64, "Saved endpoint limit reached");
        let record = Record {
            id: id.to_owned(),
            name: name.trim().into(),
            base_url: scope.clone(),
            model: config.model.trim().into(),
            scope,
            api_key: crate::secret::seal(&self.dir, "")?,
            pool_rejected: false,
            kind: config.kind,
            cliproxyapi: match (config.kind, &config.cliproxyapi) {
                (ProviderKind::CliProxyApi, Some(settings)) =>
                    crate::secret::seal(&self.dir, &serde_json::to_string(settings.as_ref())?)?,
                _ => String::new(),
            },
            protocol: None,
            native: None,
        };
        let result = public(&record);
        doc.endpoints.push(record);
        self.write(&doc)?;
        Ok(result)
    }
    pub fn remove(&self, id: &str) -> Result<()> {
        let _guard = self.lock()?;
        let mut doc = self.read()?;
        ensure!(
            doc.endpoints.iter().any(|record| record.id == id)
                || !self.configured().iter().any(|entry| entry.id == id),
            "Edit this CLIProxyAPI instance in config.yaml",
        );
        doc.endpoints.retain(|record| record.id != id);
        self.write(&doc)
    }
    fn lock(&self) -> Result<File> {
        let path = self.dir.join("endpoints.lock");
        reject_link(&path)?;
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(path)?;
        // Another window holds this for a moment. So does a program being started, which shares the
        // app's open files until it runs.
        let deadline = std::time::Instant::now() + LOCK_WAIT;
        loop {
            match file.try_lock_exclusive() {
                Ok(()) => return Ok(file),
                Err(error)
                    if error.raw_os_error() == fs2::lock_contended_error().raw_os_error()
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error) => {
                    return Err(error).context("Provider credentials are busy in another window");
                }
            }
        }
    }
    fn read(&self) -> Result<Document> {
        let path = self.dir.join("endpoints.json");
        reject_link(&path)?;
        match File::open(path) {
            Ok(file) => {
                ensure!(
                    file.metadata()?.len() <= 1_048_576,
                    "Provider credential file is too large"
                );
                serde_json::from_reader(file).context(
                    "Saved provider credentials could not be read; the file was left unchanged",
                )
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Document::default()),
            Err(error) => Err(error.into()),
        }
    }
    fn write(&self, doc: &Document) -> Result<()> {
        let path = self.dir.join("endpoints.json");
        reject_link(&path)?;
        let mut file = NamedTempFile::new_in(&self.dir)?;
        serde_json::to_writer(&mut file, doc)?;
        file.flush()?;
        file.as_file().sync_all()?;
        file.persist(path)?;
        Ok(())
    }
}
fn public(record: &Record) -> EndpointProfile {
    let native = record.native_route();
    EndpointProfile {
        id: record.id.clone(),
        name: record.name.clone(),
        base_url: record.base_url.clone(),
        model: record.model.clone(),
        has_key: !record.api_key.is_empty(),
        kind: record.kind,
        protocol: native.as_ref().and_then(|route| route.protocol.clone()),
        native,
    }
}
fn reject_link(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => ensure!(
            metadata.is_file() && !metadata.file_type().is_symlink(),
            "Provider storage path must be a regular file"
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cliproxyapi_settings_use_private_endpoint_storage() {
        use crate::cliproxyapi::{BillingGateway, CliproxyApiOptions, GroupOverride, Wire};

        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".sealed-in-tests"), []).unwrap();
        let store = EndpointStore::open(dir.path()).unwrap();
        let mut settings = CliproxyApiOptions::default();
        settings.management_api_key = "management-fixture".into();
        settings.billing = Some(BillingGateway {
            base_url: "https://billing.example/v1".into(),
            api_key: "billing-default-fixture".into(),
        });
        settings.groups.insert("xai".into(), GroupOverride {
            display_name: "Grok".into(),
            api_mode: Some(Wire::CodexResponses),
            billing_api_key: "billing-group-fixture".into(),
            ..Default::default()
        });
        let config = Config {
            base_url: "http://127.0.0.1:8317/v1".into(),
            model: "sample".into(),
            api_key: "proxy-client-fixture".into(),
            kind: ProviderKind::CliProxyApi,
            commandcode_env_zdr: None,
            cliproxyapi: Some(std::sync::Arc::new(settings)),
        };
        let public = store.save(Some("proxy"), "CLIProxyAPI", &config).unwrap();
        store.save_cleared("empty-proxy", "Disconnected proxy", &config).unwrap();
        let cleared = store.config("empty-proxy").unwrap();
        assert!(cleared.api_key.is_empty());
        assert!(cleared.cliproxyapi == config.cliproxyapi);
        let public = serde_json::to_string(&public).unwrap();
        let document = fs::read_to_string(dir.path().join("endpoints.json")).unwrap();
        for key in ["management-fixture", "billing-default-fixture", "billing-group-fixture", "proxy-client-fixture"] {
            assert!(!public.contains(key) && !document.contains(key));
        }
        let restored = store.config("proxy").unwrap();
        assert!(restored.cliproxyapi == config.cliproxyapi);
        assert_eq!(restored.api_key, config.api_key);
    }

    #[test]
    fn a_brief_holder_is_waited_for() {
        let dir = tempfile::tempdir().unwrap();
        let store = EndpointStore::open(dir.path()).unwrap();
        let held = store.lock().unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(150));
            drop(held);
        });
        store.list().unwrap();
        release.join().unwrap();
    }

    #[test]
    fn a_legacy_protocol_only_record_reads_as_a_native_route() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".sealed-in-tests"), []).unwrap();
        fs::write(dir.path().join("endpoints.json"), serde_json::json!({
            "endpoints": [{
                "id": "legacy",
                "name": "Legacy Go",
                "base_url": crate::OPENCODE_GO,
                "model": "kimi-k3",
                "scope": crate::OPENCODE_GO,
                "api_key": "legacy-fixture-key",
                "kind": "opencode_go",
                "protocol": "responses"
            }]
        }).to_string()).unwrap();
        let store = EndpointStore::open(dir.path()).unwrap();
        let profile = store.list().unwrap().into_iter().find(|profile| profile.id == "legacy").unwrap();
        assert_eq!(profile.protocol.as_deref(), Some("responses"));
        assert_eq!(profile.native.unwrap().protocol.as_deref(), Some("responses"));
        assert_eq!(store.native_route("legacy").unwrap().unwrap().protocol.as_deref(), Some("responses"));

        store.set_route("legacy", Some(&NativeRoute {
            protocol: Some("messages".into()),
            reasoning_field: Some("reasoning_content".into()),
            ..Default::default()
        })).unwrap();
        let document: serde_json::Value = serde_json::from_str(&fs::read_to_string(dir.path().join("endpoints.json")).unwrap()).unwrap();
        assert!(document["endpoints"][0].get("protocol").is_none(), "the legacy field is rewritten as native");
        assert_eq!(document["endpoints"][0]["native"]["protocol"], "messages");
        assert_eq!(store.native_route("legacy").unwrap().unwrap().reasoning_field.as_deref(), Some("reasoning_content"));
    }
    #[test]
    fn pool_diagnostics_refuse_a_different_provider_or_inconsistent_scope() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".sealed-in-tests"), []).unwrap();
        let store = EndpointStore::open(dir.path()).unwrap();
        let managed = Config {
            base_url: crate::OPENCODE_GO.into(),
            model: "kimi-k3".into(),
            api_key: "managed-fixture".into(),
            kind: ProviderKind::OpenCodeGo,
            ..Default::default()
        };
        store.save(Some("managed"), "Managed", &managed).unwrap();
        assert_eq!(store.pool_config("managed").err(), Some("saved endpoint scope unavailable"));

        let direct = Config {
            base_url: "https://private.example/v1".into(),
            model: "fixture-model".into(),
            api_key: "direct-fixture".into(),
            ..Default::default()
        };
        store.save(Some("direct"), "Direct", &direct).unwrap();
        assert!(store.pool_config("direct").unwrap() == direct);
        assert_eq!(store.credential(&direct.base_url).unwrap().as_deref(), Some("direct-fixture"));
        let mut document = store.read().unwrap();
        let record = document.endpoints.iter_mut().find(|row| row.id == "direct").unwrap();
        record.scope = "https://other.example/v1".into();
        store.write(&document).unwrap();
        assert_eq!(store.pool_config("direct").err(), Some("saved endpoint scope unavailable"));
        assert!(store.credential(&direct.base_url).unwrap().is_none());
        assert!(store.credential("https://other.example/v1").unwrap().is_none());

        fs::write(dir.path().join("endpoints.json"), "private fixture contents").unwrap();
        assert_eq!(store.pool_config("direct").err(), Some("endpoint store unreadable"));
    }

    #[test]
    fn set_protocol_writes_a_native_route() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".sealed-in-tests"), []).unwrap();
        let store = EndpointStore::open(dir.path()).unwrap();
        let config = Config {
            base_url: crate::OPENCODE_GO.into(),
            model: "kimi-k3".into(),
            api_key: "go-fixture-key".into(),
            kind: ProviderKind::OpenCodeGo,
            ..Default::default()
        };
        let saved = store.save(None, "Go", &config).unwrap();
        store.set_protocol(&saved.id, Some("responses")).unwrap();
        assert_eq!(store.native_route(&saved.id).unwrap().unwrap().protocol.as_deref(), Some("responses"));
        let document: serde_json::Value = serde_json::from_str(&fs::read_to_string(dir.path().join("endpoints.json")).unwrap()).unwrap();
        assert!(document["endpoints"][0].get("protocol").is_none());
        assert_eq!(document["endpoints"][0]["native"]["protocol"], "responses");
    }

    #[test]
    fn a_snapshot_keeps_the_key_label_and_route_together_across_edits() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".sealed-in-tests"), []).unwrap();
        let store = EndpointStore::open(dir.path()).unwrap();
        let mut config = Config {
            base_url: crate::OPENCODE_GO.into(),
            model: "kimi-k3".into(),
            api_key: "first-fixture".into(),
            kind: ProviderKind::OpenCodeGo,
            ..Default::default()
        };
        let route = NativeRoute { protocol: Some("responses".into()), ..Default::default() };
        store.save_with_route("active", "First", &config, &route).unwrap();
        let first = store.snapshot().unwrap();
        config.api_key = "second-fixture".into();
        let invalid = NativeRoute { protocol: Some("invalid protocol".into()), ..Default::default() };
        assert!(store.save_with_route("active", "Invalid", &config, &invalid).is_err());
        assert!(store.config("active").unwrap().api_key == "first-fixture");
        store.save_with_route("active", "Second", &config, &NativeRoute::default()).unwrap();
        let second = store.snapshot().unwrap();
        let (id, selected, group) = store.model_route("active").unwrap();
        assert_eq!(id, "active");
        assert!(selected.api_key == "second-fixture");
        assert!(group.is_none());
        store.remove("active").unwrap();

        let original = &first.profiles()[0];
        assert_eq!(original.name, "First");
        assert_eq!(original.native.as_ref(), Some(&route));
        assert!(first.config("active").unwrap().api_key == "first-fixture");
        assert!(first.config("other").is_err());
        assert_eq!(second.profiles()[0].name, "Second");
        assert!(second.profiles()[0].native.is_none());
        assert!(second.config("active").unwrap().api_key == "second-fixture");
        assert!(!serde_json::to_string(&second.profiles()).unwrap().contains("second-fixture"));
        assert!(store.snapshot().unwrap().config("active").is_err());
    }

    #[test]
    fn a_cleared_native_record_shadows_a_module_key_with_the_same_id() {
        let dir = tempfile::tempdir().unwrap();
        let store = EndpointStore::open(dir.path()).unwrap();
        let config = Config {
            base_url: "https://example.test/v1".into(),
            model: "fixture-model".into(),
            api_key: "module-fixture".into(),
            ..Default::default()
        };
        store.save_cleared("active", "Cleared", &config).unwrap();
        let mut snapshot = store.snapshot().unwrap();
        for id in ["active", "second"] {
            snapshot.configured.push(crate::models::ConfiguredEndpoint {
                id: id.into(), name: "Module".into(), config: config.clone(),
                preferred: false, default_group: None,
            });
        }
        let profiles = snapshot.profiles();
        assert_eq!(profiles.len(), 2);
        assert_eq!(profiles[0].name, "Cleared");
        assert!(!profiles[0].has_key);
        assert!(snapshot.config("active").unwrap().api_key.is_empty());
        assert!(profiles[1].has_key);
        assert!(snapshot.config("second").unwrap().api_key == "module-fixture");
        assert!(snapshot.config("absent").is_err());
        snapshot.saved.endpoints[0].scope = "https://different.test/v1".into();
        assert!(snapshot.config("active").is_err());
    }

    #[test]
    fn saving_an_existing_endpoint_keeps_its_native_route() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".sealed-in-tests"), []).unwrap();
        let store = EndpointStore::open(dir.path()).unwrap();
        let config = Config {
            base_url: crate::OPENCODE_GO.into(),
            model: "kimi-k3".into(),
            api_key: "go-fixture-key".into(),
            kind: ProviderKind::OpenCodeGo,
            ..Default::default()
        };
        let saved = store.save(Some("kept"), "Go", &config).unwrap();
        store.set_route(&saved.id, Some(&NativeRoute {
            protocol: Some("responses".into()),
            reasoning_field: Some("reasoning_content".into()),
            ..Default::default()
        })).unwrap();
        let again = store.save(Some(&saved.id), "Go again", &config).unwrap();
        assert_eq!(again.id, saved.id);
        let route = store.native_route(&saved.id).unwrap().unwrap();
        assert_eq!(route.protocol.as_deref(), Some("responses"));
        assert_eq!(route.reasoning_field.as_deref(), Some("reasoning_content"));
    }

    #[test]
    fn native_route_for_config_matches_kind_model_and_scope() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".sealed-in-tests"), []).unwrap();
        let store = EndpointStore::open(dir.path()).unwrap();
        let config = |model: &str| Config {
            base_url: crate::OPENCODE_GO.into(),
            model: model.into(),
            api_key: "go-fixture-key".into(),
            kind: ProviderKind::OpenCodeGo,
            ..Default::default()
        };
        let other = store.save(None, "Other", &config("other")).unwrap();
        store.set_route(&other.id, Some(&NativeRoute { protocol: Some("messages".into()), ..Default::default() })).unwrap();
        let wanted = store.save(None, "Kimi", &config("kimi-k3")).unwrap();
        store.set_route(&wanted.id, Some(&NativeRoute { protocol: Some("responses".into()), ..Default::default() })).unwrap();

        let found = store.native_route_for_config(&config("opencode-go/kimi-k3")).unwrap().unwrap();
        assert_eq!(found.protocol.as_deref(), Some("responses"));
        let other_found = store.native_route_for_config(&config("other")).unwrap().unwrap();
        assert_eq!(other_found.protocol.as_deref(), Some("messages"));

        let mut kind = config("kimi-k3");
        kind.kind = ProviderKind::Auto;
        assert!(store.native_route_for_config(&kind).unwrap().is_none());
    }

    #[test]
    fn a_cleared_credential_record_persists_without_a_key() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".sealed-in-tests"), []).unwrap();
        let store = EndpointStore::open(dir.path()).unwrap();
        // An empty key would fail `save` validation for this host; the
        // cleared record is the dedicated path that persists it anyway.
        let config = Config {
            base_url: "https://api.openai.com/v1".into(),
            model: "fixture-model".into(),
            api_key: "env-fixture-key".into(),
            ..Default::default()
        };
        let other = store.save(None, "Other", &config).unwrap();
        let cleared = store.save_cleared("active", "Remote provider", &config).unwrap();
        assert_eq!(cleared.id, "active");
        assert!(!cleared.has_key);
        let loaded = store.config("active").unwrap();
        assert!(loaded.api_key.is_empty());
        assert_eq!(loaded.model, "fixture-model");
        assert_eq!(loaded.base_url, cleared.base_url);
        let listed = store.list().unwrap();
        assert!(listed.iter().any(|profile| profile.id == "active" && !profile.has_key));
        // Clearing again stays cleared, and an explicit save resurrects it.
        assert!(!store.clear_credential("active").unwrap());
        store.save(Some("active"), "Remote provider", &config).unwrap();
        assert_eq!(store.config("active").unwrap().api_key, "env-fixture-key");

        // Replacing an existing key must leave the other endpoint untouched.
        store.save_cleared("active", "Remote provider", &config).unwrap();
        assert!(store.config("active").unwrap().api_key.is_empty());
        assert!(store.config(&other.id).unwrap().api_key == config.api_key);
        assert!(store.clear_credential(&other.id).unwrap());
        assert!(store.config(&other.id).unwrap().api_key.is_empty());
        assert!(!store.clear_credential(&other.id).unwrap());
    }

    #[test]
    fn a_cleared_credential_record_refuses_portal_oauth() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".sealed-in-tests"), []).unwrap();
        let store = EndpointStore::open(dir.path()).unwrap();
        let config = Config {
            base_url: crate::portal::INFERENCE.into(),
            model: "auto".into(),
            api_key: "oauth-fixture".into(),
            ..Default::default()
        };
        assert!(store.save_cleared("active", "Remote provider", &config).is_err());
        assert!(store.list().unwrap().iter().all(|profile| profile.id != "active"));
    }

}
