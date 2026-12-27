//! Managed configuration precedence for one profile.
//!
//! The profile registry owns this order: a local administrator document (`managed/config.json`)
//! wins over the remote layer the optional management plugin installs (`managed/remote.json`),
//! which wins over the profile's own `agent-settings.json` and the typed defaults. A pinned
//! setting cannot be changed through the profile's own write surfaces, and an edit under a pin
//! keeps the operator's stored value underneath it so removing the pin restores it.
use super::{ProfileSettings, settings_retained};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::Path,
    sync::LazyLock,
};

/// Profile-relative document an administrator pins settings in.
pub const MANAGED_DOCUMENT: &str = "managed/config.json";
/// Profile-relative document the optional management plugin installs remote settings in.
pub const REMOTE_DOCUMENT: &str = "managed/remote.json";

/// Remote configuration for one profile, written only by the optional management plugin.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RemoteConfig {
    /// Whether the pins apply. A disabled layer stays installed so re-enabling is immediate.
    pub enabled: bool,
    /// Where the fleet feed was read from; reports name it as the pin's source.
    pub origin: String,
    #[serde(default)]
    pub pins: BTreeMap<String, Value>,
}

#[derive(Deserialize)]
struct Document {
    #[serde(default)]
    pins: BTreeMap<String, Value>,
}

/// One precedence layer: the label reports name, and the leaf keys it pins.
#[derive(Clone, Debug, PartialEq)]
pub struct Layer {
    pub source: String,
    pub pins: BTreeMap<String, Value>,
}

/// One effective setting leaf and the source that decides it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Effective {
    pub key: String,
    pub value: Value,
    pub source: String,
}

/// Every effective setting of a profile, with the redacted problems the layers reported.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Report {
    pub entries: Vec<Effective>,
    pub problems: Vec<String>,
}

/// The layers that apply to one profile, highest precedence first.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Managed {
    layers: Vec<Layer>,
    problems: Vec<String>,
}

/// Feed URLs may contain private paths, credentials and signed query strings.
pub fn source_label(source: &str) -> String {
    if !source.contains("://") {
        return source.to_owned();
    }
    match reqwest::Url::parse(source) {
        Ok(url) if matches!(url.scheme(), "http" | "https") => url.origin().ascii_serialization(),
        _ => "remote source".to_owned(),
    }
}

impl Managed {
    /// Read the local managed document and the remote layer, recording what could not be used.
    /// A missing file is the ordinary case of no pin; a damaged one is a redacted problem that
    /// never stops the profile from opening.
    pub fn load(root: &Path) -> Self {
        let mut managed = Self::default();
        if let Some(text) = read_text(&root.join(MANAGED_DOCUMENT), MANAGED_DOCUMENT, &mut managed.problems) {
            match serde_json::from_str::<Document>(&text) {
                Ok(document) => managed.push(MANAGED_DOCUMENT.to_owned(), document.pins),
                Err(_) => managed.problems.push(format!("{MANAGED_DOCUMENT}: ignored, it is not a managed settings document")),
            }
        }
        if let Some(text) = read_text(&root.join(REMOTE_DOCUMENT), REMOTE_DOCUMENT, &mut managed.problems) {
            match serde_json::from_str::<RemoteConfig>(&text) {
                Ok(config) if config.enabled => managed.push(format!("remote configuration from {}", source_label(&config.origin)), config.pins),
                Ok(_) => {}
                Err(_) => managed.problems.push(format!("{REMOTE_DOCUMENT}: ignored, it is not a remote configuration document")),
            }
        }
        managed
    }

    fn push(&mut self, source: String, pins: BTreeMap<String, Value>) {
        let mut kept = BTreeMap::new();
        for (key, value) in pins {
            if pin_is_valid(&key, &value) {
                kept.insert(key, value);
            } else {
                self.problems.push(format!("{source}: ignored setting '{}'", shown_key(&key)));
            }
        }
        if !kept.is_empty() {
            self.layers.push(Layer { source, pins: kept });
        }
    }

    pub fn layers(&self) -> &[Layer] {
        &self.layers
    }

    /// Problems a report can show: a document name or a setting key, never a value.
    pub fn problems(&self) -> &[String] {
        &self.problems
    }

    /// The source that pins `key`, if any layer holds it.
    pub fn pinned_by(&self, key: &str) -> Option<&str> {
        self.layers.iter().find_map(|layer| {
            layer.pins.keys().any(|pin| covers(pin, key)).then_some(layer.source.as_str())
        })
    }

    /// Refuse a write the pins decide, naming the source that pins the setting.
    pub fn refuse(&self, key: &str) -> Result<()> {
        if let Some(source) = self.pinned_by(key) {
            bail!("Cannot set '{key}': it is managed by {source} and cannot be changed.");
        }
        Ok(())
    }

    /// Overlay every pin on a settings document, lowest precedence first.
    pub fn apply(&self, document: &mut Value) {
        for layer in self.layers.iter().rev() {
            for (key, value) in &layer.pins {
                set_path(document, key, value.clone());
            }
        }
    }

    /// The effective settings: the saved profile with the pins overlaid.
    pub fn resolve(&self, saved: &ProfileSettings) -> Result<ProfileSettings> {
        if self.layers.is_empty() {
            return Ok(saved.clone());
        }
        let mut document = serde_json::to_value(saved)?;
        self.apply(&mut document);
        serde_json::from_value(document).context("The pinned settings do not form a valid profile")
    }

    /// Put the operator's stored value back under every pin, so an edit made while a pin is
    /// active still leaves their own override in `agent-settings.json`. A pin inside a container
    /// the operator never stored (`warlock: null`) also drops the container the resolved
    /// settings materialized, unless another edit in the same save changed something inside it.
    pub fn restore(&self, document: &mut Value, saved: &ProfileSettings, previous: &ProfileSettings) -> Result<()> {
        let saved = serde_json::to_value(saved)?;
        let previous = serde_json::to_value(previous)?;
        for layer in &self.layers {
            for key in layer.pins.keys() {
                match get_path(&saved, key) {
                    Some(value) => set_path(document, key, value.clone()),
                    None => {
                        remove_path(document, key);
                        self.drop_materialized(document, &saved, &previous, key);
                    }
                }
            }
        }
        Ok(())
    }

    /// Undo a container the resolved settings materialized for a pin the operator never stored,
    /// while no field inside it that the pins do not own differs from the settings before the
    /// edit: the operator's absent (`null`) or missing container comes back as it was.
    fn drop_materialized(&self, document: &mut Value, saved: &Value, previous: &Value, key: &str) {
        let Some((mut container, _)) = key.rsplit_once('.') else { return };
        loop {
            let stored = get_path(saved, container).cloned();
            if matches!(stored, Some(Value::Object(_))) {
                return;
            }
            let current = get_path(document, container).cloned().unwrap_or(Value::Null);
            let before = get_path(previous, container).cloned().unwrap_or(Value::Null);
            if self.unpinned_leaves(container, &current) != self.unpinned_leaves(container, &before) {
                return;
            }
            match stored {
                Some(value) => set_path(document, container, value),
                None => remove_path(document, container),
            }
            let Some((parent, _)) = container.rsplit_once('.') else { return };
            container = parent;
        }
    }

    /// The leaves of one container that no pin owns, under their full dotted path.
    fn unpinned_leaves(&self, container: &str, value: &Value) -> BTreeMap<String, Value> {
        leaves_of(value)
            .into_iter()
            .map(|(leaf, value)| (format!("{container}.{leaf}"), value))
            .filter(|(leaf, _)| self.pinned_by(leaf).is_none())
            .collect()
    }
}

/// Read the effective settings of one profile: the saved file, the defaults and every layer,
/// with the source that decides each leaf and the problems the layers reported.
pub fn report(root: &Path) -> Result<Report> {
    let managed = Managed::load(root);
    let saved = ProfileSettings::read_saved(root)?;
    let raw = ProfileSettings::saved_document(root)?.unwrap_or(Value::Null);
    let raw_leaves = leaves_of(&raw);
    let mut document = serde_json::to_value(&saved)?;
    managed.apply(&mut document);
    let entries = leaves_of(&document)
        .into_iter()
        .filter(|(key, _)| !internal(key))
        .map(|(key, value)| {
            let source = managed.pinned_by(&key).map(str::to_owned).unwrap_or_else(|| {
                if raw_leaves.contains_key(&key) { "profile".to_owned() } else { "default".to_owned() }
            });
            Effective { key, value, source }
        })
        .collect();
    Ok(Report { entries, problems: managed.problems })
}

/// Install the management plugin's remote configuration for one profile.
pub fn save_remote(root: &Path, config: &RemoteConfig) -> Result<()> {
    let directory = root.join("managed");
    fs::create_dir_all(&directory).context("Could not create the managed directory")?;
    let mut file = tempfile::NamedTempFile::new_in(&directory)?;
    serde_json::to_writer_pretty(&mut file, config)?;
    file.write_all(b"\n")?;
    file.as_file().sync_all()?;
    crate::history::persist_with_retry(file, &directory.join("remote.json")).context("Could not save remote configuration")?;
    Ok(())
}

/// Read the installed remote configuration, when a management plugin wrote one.
pub fn load_remote(root: &Path) -> Result<Option<RemoteConfig>> {
    match fs::read_to_string(root.join(REMOTE_DOCUMENT)) {
        // A type mismatch can put the original private value into a serde error.
        Ok(text) => serde_json::from_str(&text).map(Some).map_err(|error| {
            anyhow::anyhow!("Could not read the remote configuration at line {}, column {}", error.line(), error.column())
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("Could not read the remote configuration"),
    }
}

fn read_text(path: &Path, label: &str, problems: &mut Vec<String>) -> Option<String> {
    match fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => {
            problems.push(format!("{label}: could not be read"));
            None
        }
    }
}

/// A key as a diagnostic names it: no value, and bounded so a damaged document cannot print
/// arbitrary text into a report.
fn shown_key(key: &str) -> String {
    key.chars()
        .take(64)
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') { c } else { '?' })
        .collect()
}

/// Whether a pin names one real profile setting, leaves a value the typed settings accept, and
/// does not touch the document's own bookkeeping.
fn pin_is_valid(key: &str, value: &Value) -> bool {
    if internal(key) {
        return false;
    }
    static DEFAULTS: LazyLock<Value> = LazyLock::new(|| {
        serde_json::to_value(ProfileSettings::default()).expect("the default settings serialize")
    });
    let mut document = DEFAULTS.clone();
    set_path(&mut document, key, value.clone());
    let Ok(settings) = serde_json::from_value::<ProfileSettings>(document) else { return false };
    if settings.validate().is_err() {
        return false;
    }
    let Ok(saved) = serde_json::to_value(&settings) else { return false };
    get_path(&saved, key).is_some_and(|found| settings_retained(value, found))
}

/// The document's own bookkeeping: its format version and the memory delivery revision, which
/// a report omits and a pin cannot name.
fn internal(key: &str) -> bool {
    matches!(key.split('.').next(), Some("settings_version" | "memory_provider_revision"))
}

/// Whether a pin at `pin` decides a write to `key`: the same setting, a setting inside the
/// pinned value, or the pinned setting's own container.
fn covers(pin: &str, key: &str) -> bool {
    pin == key
        || pin.strip_prefix(key).is_some_and(|rest| rest.starts_with('.'))
        || key.strip_prefix(pin).is_some_and(|rest| rest.starts_with('.'))
}

/// Every leaf of a settings document under its dotted key; objects recurse and arrays, scalars
/// and an empty object's absence are leaves.
fn leaves_of(value: &Value) -> BTreeMap<String, Value> {
    let mut leaves = BTreeMap::new();
    flatten(value, "", &mut leaves);
    leaves
}

fn flatten(value: &Value, prefix: &str, leaves: &mut BTreeMap<String, Value>) {
    if let Value::Object(fields) = value {
        for (name, child) in fields {
            let key = if prefix.is_empty() { name.clone() } else { format!("{prefix}.{name}") };
            flatten(child, &key, leaves);
        }
        return;
    }
    leaves.insert(prefix.to_owned(), value.clone());
}

/// Set one dotted leaf, creating the objects above it when the document does not hold them.
fn set_path(document: &mut Value, key: &str, value: Value) {
    let mut segments = key.split('.');
    let last = segments.next_back().expect("a split always yields one segment");
    let mut node = document;
    for segment in segments {
        if !node.is_object() {
            *node = Value::Object(Map::new());
        }
        node = node.as_object_mut().expect("checked above").entry(segment).or_insert(Value::Null);
    }
    if !node.is_object() {
        *node = Value::Object(Map::new());
    }
    node.as_object_mut().expect("checked above").insert(last.to_owned(), value);
}

/// Read one dotted leaf when every segment is an object field.
fn get_path<'a>(document: &'a Value, key: &str) -> Option<&'a Value> {
    let mut node = document;
    for segment in key.split('.') {
        node = node.as_object()?.get(segment)?;
    }
    Some(node)
}

/// Drop one dotted leaf when its container is an object.
fn remove_path(document: &mut Value, key: &str) {
    let mut segments: Vec<&str> = key.split('.').collect();
    let leaf = segments.pop().expect("a split always yields one segment");
    let mut node = document;
    for segment in segments {
        match node.as_object_mut().and_then(|fields| fields.get_mut(segment)) {
            Some(child) => node = child,
            None => return,
        }
    }
    if let Some(fields) = node.as_object_mut() {
        fields.remove(leaf);
    }
}

#[cfg(test)]
mod tests;
