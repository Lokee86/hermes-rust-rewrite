//! Optional management plugin: fleet distribution feeds and service-specific remote
//! configuration.
//!
//! A deployment publishes a feed document that lists the distributions it offers and the
//! settings each service pins. The plugin installs one profile's pins as the registry's remote
//! layer, so the core gateway works without this crate: when the plugin is absent no remote
//! layer is installed, and a disabled layer leaves the operator's own settings in force.
//!
//! Every report this crate produces names a setting key, a service or a distribution, never a
//! pinned value.
use anyhow::{Context, Result, ensure};
use mercury_engine::settings::managed::{self, Managed, RemoteConfig};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs,
    io::Read,
    path::{Path, PathBuf},
};

/// The feed format this plugin reads.
pub const FEED_VERSION: u32 = 1;

/// Maximum size of a decoded fleet document, matching the plugin catalog.
const MAX_FEED_BYTES: usize = 16 * 1024 * 1024;

/// A fleet feed: the distributions it offers and the pins its services apply.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Feed {
    pub version: u32,
    #[serde(default, deserialize_with = "unique_map")]
    pub services: BTreeMap<String, Service>,
    #[serde(default, deserialize_with = "unique_map")]
    pub profiles: BTreeMap<String, ProfileConfig>,
    #[serde(default)]
    pub distributions: Vec<Distribution>,
}

/// One service's remote configuration: the settings it pins for every profile it serves.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Service {
    #[serde(default, deserialize_with = "unique_map")]
    pub pins: BTreeMap<String, Value>,
}

/// A profile's entry: the service it runs as, and settings pinned for it alone.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProfileConfig {
    #[serde(default)]
    pub service: Option<String>,
    #[serde(default, deserialize_with = "unique_map")]
    pub pins: BTreeMap<String, Value>,
}

/// Reject ambiguous entries before they can replace an installed restriction.
fn unique_map<'de, D, T>(deserializer: D) -> std::result::Result<BTreeMap<String, T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct UniqueMap<T>(std::marker::PhantomData<T>);

    impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for UniqueMap<T> {
        type Value = BTreeMap<String, T>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a map with unique keys")
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(self, mut entries: A) -> std::result::Result<Self::Value, A::Error> {
            let mut map = BTreeMap::new();
            while let Some((key, value)) = entries.next_entry::<String, T>()? {
                if map.insert(key, value).is_some() {
                    return Err(serde::de::Error::custom("duplicate map entry"));
                }
            }
            Ok(map)
        }
    }

    deserializer.deserialize_map(UniqueMap(std::marker::PhantomData))
}

/// One distribution the fleet feed offers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Distribution {
    pub name: String,
    pub source: String,
    #[serde(default)]
    pub version: String,
}

/// Where a feed argument points: a local document, or an https URL (plaintext only on loopback).
#[derive(Clone, Debug, PartialEq)]
pub enum FeedSource {
    Path(PathBuf),
    Url(String),
}

/// What a refresh, enable or disable changed, named without any pinned value.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Summary {
    pub profile: String,
    pub origin: String,
    pub service: Option<String>,
    pub enabled: bool,
    pub pins: Vec<String>,
    pub problems: Vec<String>,
}

/// Reads a feed URL. The command installs [`Https`]; fixtures hand in their own.
pub trait Fetch {
    fn get(&self, url: &str) -> Result<String>;
}

/// The real feed client: one bounded request, refusing any non-success answer.
pub struct Https;

impl Fetch for Https {
    fn get(&self, url: &str) -> Result<String> {
        let origin = managed::source_label(url);
        let response = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(20))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("Could not start the management feed client")?
            .get(url)
            .send()
            .map_err(reqwest::Error::without_url)
            .with_context(|| format!("Could not read the management feed at {origin}"))?;
        ensure!(response.status().is_success(), "The management feed at {origin} answered {}", response.status().as_u16());
        // A fragment may parse as a valid feed with no profile pins.
        ensure!(
            response.status() != reqwest::StatusCode::PARTIAL_CONTENT
                && !response.headers().contains_key(reqwest::header::CONTENT_RANGE),
            "The management feed at {origin} returned partial content"
        );
        feed_text(response)
    }
}

fn check_feed_size(bytes: usize) -> Result<()> {
    ensure!(bytes <= MAX_FEED_BYTES, "The management feed is too large (maximum 16 MiB)");
    Ok(())
}

/// Apply the same byte limit to files and responses, including streams that
/// omit a content length. A failed read must not disclose the request URL.
fn feed_text(reader: impl Read) -> Result<String> {
    let mut bytes = Vec::new();
    reader.take(MAX_FEED_BYTES as u64 + 1).read_to_end(&mut bytes)
        .map_err(|_| anyhow::anyhow!("Could not read the management feed body"))?;
    check_feed_size(bytes.len())?;
    String::from_utf8(bytes).map_err(|_| anyhow::anyhow!("The management feed must be UTF-8"))
}

/// Resolve a feed argument: an https URL, a loopback plaintext URL, or a local path.
pub fn feed_source(raw: &str) -> Result<FeedSource> {
    if raw.starts_with("https://") {
        return Ok(FeedSource::Url(raw.to_owned()));
    }
    if raw.starts_with("http://") {
        ensure!(loopback_authority(raw), "A plaintext management feed URL must name the loopback interface");
        return Ok(FeedSource::Url(raw.to_owned()));
    }
    ensure!(!raw.contains("://"), "The management feed must be a local path or an https URL");
    Ok(FeedSource::Path(PathBuf::from(raw)))
}

/// Whether a plaintext URL names this machine: `127.0.0.1`, `localhost` or `[::1]`.
fn loopback_authority(raw: &str) -> bool {
    let authority = raw["http://".len()..].split('/').next().unwrap_or_default();
    let host = match authority.rsplit_once(':') {
        Some((host, port)) if port.chars().all(|c| c.is_ascii_digit()) => host,
        _ => authority,
    };
    matches!(host, "127.0.0.1" | "localhost" | "[::1]")
}

fn read_feed(source: &FeedSource, fetch: &dyn Fetch) -> Result<Feed> {
    let text = match source {
        FeedSource::Path(path) => {
            let file = fs::File::open(path).with_context(|| format!("Could not read the management feed at {}", path.display()))?;
            feed_text(file)?
        }
        FeedSource::Url(url) => fetch.get(url)?,
    };
    // A custom fetcher may supply the complete body directly.
    check_feed_size(text.len())?;
    let feed: Feed = serde_json::from_str(&text).map_err(|error| {
        anyhow::anyhow!("The management feed is not a valid JSON document at line {}, column {}", error.line(), error.column())
    })?;
    ensure!(feed.version == FEED_VERSION, "Unsupported management feed version {}", feed.version);
    Ok(feed)
}

/// The pins a feed holds for one profile: its service's settings with the profile's own on top.
pub fn pins_for(feed: &Feed, profile: &str) -> Result<(Option<String>, BTreeMap<String, Value>)> {
    let entry = feed.profiles.get(profile).cloned().unwrap_or_default();
    let mut pins = BTreeMap::new();
    if let Some(name) = &entry.service {
        let service = feed
            .services
            .get(name)
            .with_context(|| format!("The feed does not define the service {name} that profile {profile} selects"))?;
        pins.extend(service.pins.clone());
    }
    pins.extend(entry.pins);
    Ok((entry.service, pins))
}

fn summary(root: &Path, profile: &str, config: &RemoteConfig, service: Option<String>) -> Summary {
    let label = format!("remote configuration from {}", config.origin);
    let managed = Managed::load(root);
    let pins = managed
        .layers()
        .iter()
        .find(|layer| layer.source == label)
        .map(|layer| layer.pins.keys().cloned().collect())
        .unwrap_or_default();
    Summary {
        profile: profile.to_owned(),
        origin: config.origin.clone(),
        service,
        enabled: config.enabled,
        pins,
        problems: managed.problems().to_vec(),
    }
}

/// Install the feed's pins for one profile as the registry's remote layer.
pub fn refresh(root: &Path, profile: &str, raw_source: &str, fetch: &dyn Fetch) -> Result<Summary> {
    let source = feed_source(raw_source)?;
    let feed = read_feed(&source, fetch)?;
    let (service, pins) = pins_for(&feed, profile)?;
    let config = RemoteConfig { enabled: true, origin: managed::source_label(raw_source), pins };
    managed::save_remote(root, &config)?;
    Ok(summary(root, profile, &config, service))
}

/// Turn the installed remote layer on or off. The operator's own settings are never written,
/// so disabling the layer puts their stored values back in force.
pub fn set_enabled(root: &Path, profile: &str, enabled: bool) -> Result<Summary> {
    let mut config = managed::load_remote(root)?.with_context(|| format!("No remote configuration is installed for {profile}"))?;
    config.origin = managed::source_label(&config.origin);
    config.enabled = enabled;
    managed::save_remote(root, &config)?;
    Ok(summary(root, profile, &config, None))
}

/// The distributions the fleet feed offers.
pub fn distributions(raw_source: &str, fetch: &dyn Fetch) -> Result<Vec<Distribution>> {
    let source = feed_source(raw_source)?;
    Ok(read_feed(&source, fetch)?.distributions)
}

/// Install the distribution a fleet feed names into the profile store at `store`.
pub fn install(store: &Path, raw_source: &str, name: &str, fetch: &dyn Fetch) -> Result<mercury_library::distribution::Report> {
    install_from_feed(Some(store), raw_source, name, fetch)
}

fn install_from_feed(store: Option<&Path>, raw_source: &str, name: &str, fetch: &dyn Fetch) -> Result<mercury_library::distribution::Report> {
    let source = feed_source(raw_source)?;
    let feed = read_feed(&source, fetch)?;
    let mut matches = feed.distributions.iter().filter(|entry| entry.name == name);
    let entry = matches.next()
        .with_context(|| format!("The feed does not offer a distribution named {name}"))?;
    ensure!(matches.next().is_none(), "The feed offers multiple distributions named {name}");
    let library = match store {
        Some(path) => mercury_library::Library::open(path)?,
        None => mercury_library::Library::open_default()?,
    };
    library.registry()?.install_distribution(&entry.source, Some(&entry.name))
}

fn profile_home(store: Option<&Path>, profile: &str) -> Result<PathBuf> {
    let store = match store {
        Some(path) => path.to_owned(),
        None => mercury_library::Library::open_default()?.root().to_owned(),
    };
    if profile == "default" {
        return Ok(store);
    }
    let registry = mercury_library::Library::open(&store)?.registry()?;
    let home = registry.profile_path(profile)?;
    ensure!(home.is_dir(), "Profile {profile} does not exist");
    Ok(home)
}

fn text(summary: &Summary) -> String {
    let state = if summary.enabled { "Enabled" } else { "Disabled" };
    let service = summary.service.as_deref().map(|name| format!(" (service {name})")).unwrap_or_default();
    let mut lines = vec![format!("{state} remote configuration for {} from {}{service}", summary.profile, summary.origin)];
    if !summary.pins.is_empty() {
        lines.push(format!("  pinned: {}", summary.pins.join(", ")));
    }
    for problem in &summary.problems {
        lines.push(format!("  warning: {problem}"));
    }
    format!("{}\n", lines.join("\n"))
}

const HELP: &str = "Usage: mercury-gateway management <command> [options]

  management feed <source>                         List the distributions the feed offers
  management refresh <source> [--profile NAME]     Install the feed's pins for one profile
  management disable [--profile NAME]              Stop applying the remote layer
  management enable [--profile NAME]               Apply the installed remote layer again
  management install <source> <name>               Install a distribution the feed names

<source> is a local feed document or an https URL. A plaintext URL is accepted only on the
loopback interface. Pins apply with managed precedence: a local managed/config.json pin wins
over the remote layer, and both win over the profile's own settings. Disabling the remote
layer never rewrites the profile's stored settings, so the operator's values return.

  --data-dir PATH  Use the profile store at PATH instead of the current profile.
  --profile NAME   Act on the named profile instead of default.

This command exists only in a gateway built with --features management.";

/// Run one management command against a store or the current profile.
pub fn execute(args: &[String], fetch: &dyn Fetch) -> Result<String> {
    let mut words: Vec<&str> = Vec::new();
    let mut store: Option<PathBuf> = None;
    let mut profile = "default".to_owned();
    let mut args = args.iter();
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "--data-dir" => store = Some(PathBuf::from(args.next().context("--data-dir requires a path")?)),
            "--profile" => profile = args.next().context("--profile requires a profile name")?.clone(),
            "--help" | "-h" => return Ok(HELP.to_owned()),
            word => words.push(word),
        }
    }
    match words.as_slice() {
        ["feed", source] => {
            let listing = distributions(source, fetch)?;
            let lines: Vec<String> = listing.into_iter().map(|entry| format!("{} {}\t{}", entry.name, if entry.version.is_empty() { "-" } else { &entry.version }, managed::source_label(&entry.source))).collect();
            Ok(format!("{}\n", lines.join("\n")))
        }
        ["refresh", source] => {
            let home = profile_home(store.as_deref(), &profile)?;
            Ok(text(&refresh(&home, &profile, source, fetch)?))
        }
        ["disable"] => {
            let home = profile_home(store.as_deref(), &profile)?;
            Ok(text(&set_enabled(&home, &profile, false)?))
        }
        ["enable"] => {
            let home = profile_home(store.as_deref(), &profile)?;
            Ok(text(&set_enabled(&home, &profile, true)?))
        }
        ["install", source, name] => {
            let report = install_from_feed(store.as_deref(), source, name, fetch)?;
            Ok(format!("Installed {} {} from {}\n", report.name, report.version, managed::source_label(&report.source)))
        }
        ["feed" | "refresh" | "install" | "disable" | "enable", ..] => {
            anyhow::bail!("Use `mercury-gateway management --help` for the supported command arguments")
        }
        _ => Ok(HELP.to_owned()),
    }
}

/// The `management` command word of the gateway executable.
pub fn run(args: impl Iterator<Item = String>) -> Result<()> {
    let args: Vec<String> = args.collect();
    println!("{}", execute(&args, &Https)?);
    Ok(())
}

#[cfg(test)]
mod tests;
