//! Plugin catalog refresh and updates. A copy of the upstream agent's plugin catalog ships inside the
//! app; each launch of the app, and once a day while the gateway runs, the catalog the upstream agent
//! publishes is fetched again. New plugins appear on the plugin page and installed plugins move
//! to their new pins without a new release. An update only ever moves a plugin to a catalog pin,
//! never to a repository's newest commit. Each update goes through `install`, which keeps the
//! working copy when anything fails and keeps a switched-off plugin off. A plugin the catalog
//! withdraws is no longer offered or updated; an installed copy is reported, not removed.
use super::{CatalogEntry, Installed, PluginSource, dir, installed, valid_name};
use crate::profile_home::ProfileTarget;
use anyhow::{Context, Result, ensure};
use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{fs, path::{Path, PathBuf}};

/// The plugin catalog the upstream agent publishes, regenerated whenever an entry changes.
pub const CATALOG_URL: &str = "https://hermes-agent.nousresearch.com/docs/api/plugin-catalog.json";
/// Hosts the catalog may be served from: the published address and the Pages site it redirects to.
const CATALOG_HOSTS: &[&str] = &["hermes-agent.nousresearch.com", "nousresearch.github.io"];
/// The longest a fetched catalog may be. The published one is about 6 MB.
const MAX_LIVE_BYTES: usize = 32 * 1024 * 1024;
/// The longest the cached rows may be once unpacked.
const MAX_CATALOG_BYTES: usize = 16 * 1024 * 1024;
/// How long after a run the next one is due.
pub const INTERVAL_SECS: i64 = 24 * 60 * 60;

/// One catalog row: what the plugin page shows plus the pin `install` reads.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Row {
    pub name: String, pub description: String, pub category: String, pub url: String, pub entry: CatalogEntry,
    /// The systems the plugin supports, as the catalog's `platforms` lists them; empty runs anywhere.
    pub platforms: Vec<String>,
    /// A catalog default: installed and enabled once in every supporting home, so the
    /// desktop Market hides an installed copy while the installed view keeps its controls.
    pub default: bool,
}

impl Row {
    /// Whether the plugin supports this system. Only such rows are offered or installed.
    pub fn runs_here(&self) -> bool { runs_here(&self.platforms) }
}

fn runs_here(platforms: &[String]) -> bool { platforms.is_empty() || platforms.iter().any(|p| p == host_platform()) }

/// A declaration no system matches. A nonempty `platforms` with no usable name is a restriction
/// the catalog meant to make, so it must not read as "runs anywhere".
const UNRECOGNIZED: &str = "unrecognized";

/// The catalog's `platforms`: missing, null or `[]` runs anywhere; a non-text entry, or a value
/// that is not a list, is kept as [`UNRECOGNIZED`] so a malformed restriction stays a restriction.
fn platforms(value: Option<&Value>) -> Vec<String> {
    match value {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(systems)) => systems.iter().map(|system| system.as_str().unwrap_or(UNRECOGNIZED).to_owned()).collect(),
        Some(_) => vec![UNRECOGNIZED.to_owned()],
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Outcome {
    Updated { name: String, from: String, to: String },
    Failed { name: String, error: String },
    /// Installed, but the catalog withdrew it; `reason` is the catalog's own note.
    Withdrawn { name: String, reason: String },
}

/// A plugin the catalog no longer offers, with the catalog's reason.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Withdrawn {
    pub name: String,
    #[serde(default)]
    pub reason: String,
}

/// What the last daily run did, kept in the profile for the plugin page.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Status {
    /// Unix seconds of the last finished run.
    pub checked_at: Option<i64>,
    /// Set when the catalog could not be refreshed, so automatic updates were deferred.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_error: Option<String>,
    #[serde(default)]
    pub outcomes: Vec<Outcome>,
    /// The published catalog's validator, so an unchanged catalog is not downloaded again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    /// Plugins the catalog withdrew, kept so the cached catalog stays filtered.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub withdrawn: Vec<Withdrawn>,
}

fn cache(root: &Path) -> PathBuf { dir(root).join("catalog.json.gz") }
fn status_path(root: &Path) -> PathBuf { dir(root).join("auto-update.json") }

fn text(row: &[Value], i: usize) -> String { row.get(i).and_then(Value::as_str).unwrap_or_default().to_owned() }

/// Parse a gzipped catalog, keeping only rows `install` would accept. Rows for every system stay in;
/// [`catalog`] leaves out the ones that do not run here.
pub fn parse(gz: &[u8]) -> Result<Vec<Row>> { parse_table(gz).map(|table| table.rows) }

/// Platform data lets us display a cache safely. Reusing its ETag also requires default flags.
struct CatalogTable {
    rows: Vec<Row>,
    has_platforms: bool,
    has_defaults: bool,
}

fn parse_table(gz: &[u8]) -> Result<CatalogTable> {
    let mut json = Vec::new();
    std::io::Read::read_to_end(&mut std::io::Read::take(GzDecoder::new(gz), MAX_CATALOG_BYTES as u64 + 1), &mut json).context("The plugin catalog is not gzip")?;
    ensure!(json.len() <= MAX_CATALOG_BYTES, "The plugin catalog is too large");
    let rows: Vec<Vec<Value>> = serde_json::from_slice(&json).context("The plugin catalog is not a list of rows")?;
    let has_platforms = rows.iter().all(|row| row.get(8).is_some());
    let has_defaults = rows.iter().all(|row| row.get(9).is_some_and(Value::is_boolean));
    let rows: Vec<Row> = rows.iter().map(|r| Row {
        name: text(r, 0), description: text(r, 1), category: text(r, 2), url: text(r, 3),
        entry: CatalogEntry { name: text(r, 0), title: text(r, 4), repo: text(r, 5), sha: text(r, 6), subdir: text(r, 7) },
        platforms: platforms(r.get(8)),
        default: r.get(9).and_then(Value::as_bool).unwrap_or(false),
    }).filter(|row| valid_name(&row.name) && PluginSource::from_catalog(&row.entry).is_ok()).collect();
    ensure!(!rows.is_empty(), "The plugin catalog has no plugins");
    Ok(CatalogTable { rows, has_platforms, has_defaults })
}

/// The operating system names the catalog's `platforms` lists use.
fn host_platform() -> &'static str {
    match std::env::consts::OS { "macos" => "macos", "windows" => "windows", _ => "linux" }
}

/// Whether the published entry is a catalog default. Only official and verified tiers may ship
/// one. Version-gated specs (`default: ">=X"`) are not evaluated, as on cores before that form:
/// Mercury carries no upstream release number to compare, and skipping a default only leaves
/// discovery unfiltered.
fn catalog_default(entry: &Value) -> bool {
    matches!(entry["tier"].as_str(), Some("official" | "verified"))
        && entry.get("default") == Some(&Value::Bool(true))
}

fn withdrawals(live: &Value) -> Result<Vec<Withdrawn>> {
    let Some(removed) = live.get("removed") else { return Ok(Vec::new()); };
    let rows = removed.as_array().context("The plugin catalog withdrawal list is invalid")?;
    rows.iter().map(|row| {
        ensure!(row.is_object(), "The plugin catalog has an invalid withdrawal");
        let item: Withdrawn = serde_json::from_value(row.clone())
            .map_err(|_| anyhow::anyhow!("The plugin catalog has an invalid withdrawal"))?;
        ensure!(!item.name.is_empty() && !item.name.contains(char::is_whitespace)
            && !item.name.contains(char::is_control), "The plugin catalog has an invalid withdrawal name");
        Ok(item)
    }).collect()
}

/// Rows from the catalog the upstream agent publishes, leaving out hidden and withdrawn plugins. Rows for
/// every system stay in, so a cache carried to another system in a profile export still offers
/// that system's plugins. One malformed listing drops that listing only. A malformed withdrawal
/// rejects the refresh because ignoring it could make a withdrawn plugin eligible for updates.
pub fn parse_live(json: &[u8]) -> Result<(Vec<Row>, Vec<Withdrawn>)> {
    ensure!(json.len() <= MAX_LIVE_BYTES, "The plugin catalog is too large");
    let live: Value = serde_json::from_slice(json).context("The plugin catalog is not JSON")?;
    let withdrawn = withdrawals(&live)?;
    let field = |entry: &Value, key: &str| entry[key].as_str().unwrap_or_default().to_owned();
    let rows: Vec<Row> = live["entries"].as_array().context("The plugin catalog has no entries")?.iter()
        .filter(|entry| entry["hidden"].as_bool() != Some(true))
        .map(|entry| {
            let name = field(entry, "name");
            let repo = field(entry, "repo");
            let url = entry["docs_url"].as_str().filter(|url| url.starts_with("https://")).map_or_else(|| repo.clone(), str::to_owned);
            let title = entry["title"].as_str().filter(|title| !title.is_empty()).map_or_else(|| name.clone(), str::to_owned);
            Row {
                description: field(entry, "description"), category: field(entry, "category"), url,
                entry: CatalogEntry { name: name.clone(), title, repo, sha: field(entry, "sha"), subdir: field(entry, "subdir") },
                platforms: platforms(entry.get("platforms")),
                default: catalog_default(entry),
                name,
            }
        })
        .filter(|row| !withdrawn.iter().any(|gone| gone.name == row.name))
        .filter(|row| valid_name(&row.name) && PluginSource::from_catalog(&row.entry).is_ok())
        .collect();
    ensure!(!rows.is_empty(), "The plugin catalog has no plugins");
    Ok((rows, withdrawn))
}

/// The cached form of a catalog: gzipped `[name, description, category, url, title, repo, sha, subdir, platforms, default]` rows.
fn encode(rows: &[Row]) -> Result<Vec<u8>> {
    let table: Vec<Value> = rows.iter().map(|row| serde_json::json!([
        row.name, row.description, row.category, row.url,
        row.entry.title, row.entry.repo, row.entry.sha, row.entry.subdir, row.platforms, row.default,
    ])).collect();
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    std::io::Write::write_all(&mut encoder, &serde_json::to_vec(&table)?)?;
    Ok(encoder.finish()?)
}

/// Keep installed plugins visible offline when an older cache only lacks default flags.
/// A cache without platforms could offer plugins for a different system after a profile move.
fn cached(root: &Path) -> Option<CatalogTable> {
    fs::read(cache(root)).ok().and_then(|bytes| parse_cache(&bytes).ok())
}

/// Only an absent record means there is no history. A dangling link must not
/// look like a fresh profile, and a special file must not block the reviewer.
fn review_record(path: &Path) -> Result<Option<Vec<u8>>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure!(metadata.is_file(), "Expected a regular plugin catalog record");
    ensure!(metadata.len() <= MAX_LIVE_BYTES as u64, "The plugin catalog record is too large");
    read_record_bytes(fs::File::open(path)?).map(Some)
}

// A record can grow between the metadata check and the read.
fn read_record_bytes(reader: impl std::io::Read) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut reader.take(MAX_LIVE_BYTES as u64 + 1), &mut bytes)?;
    ensure!(bytes.len() <= MAX_LIVE_BYTES, "The plugin catalog record is too large");
    Ok(bytes)
}

fn parse_cache(bytes: &[u8]) -> Result<CatalogTable> {
    let table = parse_table(bytes)?;
    ensure!(table.has_platforms, "The cached plugin catalog lacks platform data");
    Ok(table)
}

fn bundled() -> Vec<Row> { parse(include_bytes!("../../assets/catalog/plugins.json.gz")).unwrap_or_default() }

/// The newest catalog this profile has: the last fetched copy, else the bundled one, without
/// the plugins the catalog has since withdrawn or that do not run on this system.
pub fn catalog(root: &Path) -> Vec<Row> {
    available(cached(root), status(root))
}

/// An import review requires readable pins and withdrawal records.
/// A new profile with no update history can still review the bundled catalog.
pub fn catalog_for_review(root: &Path) -> Result<Vec<Row>> {
    match fs::symlink_metadata(dir(root)) {
        Ok(metadata) => ensure!(metadata.is_dir(), "Expected a profile plugin directory"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(available(None, Status::default())),
        Err(error) => return Err(error.into()),
    }
    let status = review_record(&status_path(root))?.as_deref().map(serde_json::from_slice).transpose()?.unwrap_or_default();
    let table = review_record(&cache(root))?.as_deref().map(parse_cache).transpose()?;
    Ok(available(table, status))
}

fn available(table: Option<CatalogTable>, status: Status) -> Vec<Row> {
    let withdrawn = status.withdrawn;
    let rows = table.map(|table| table.rows).unwrap_or_else(bundled);
    rows.into_iter().filter(|row| row.runs_here() && !withdrawn.iter().any(|gone| gone.name == row.name)).collect()
}

/// Keep a fetched catalog for `catalog`. Only a catalog that parses replaces the cached copy.
fn store_catalog(root: &Path, gz: &[u8]) -> Result<Vec<Row>> {
    let rows = parse(gz)?;
    fs::create_dir_all(dir(root))?;
    let staged = tempfile::NamedTempFile::new_in(dir(root))?;
    fs::write(staged.path(), gz)?;
    staged.persist(cache(root)).context("Could not save the plugin catalog")?;
    Ok(rows)
}

pub fn status(root: &Path) -> Status {
    fs::read(status_path(root)).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default()
}

pub fn save_status(profile: &(impl ProfileTarget + ?Sized), status: &Status) -> Result<()> {
    let write = profile.lock_for_write()?;
    let root = write.root;
    fs::create_dir_all(dir(root))?;
    let staged = tempfile::NamedTempFile::new_in(dir(root))?;
    fs::write(staged.path(), serde_json::to_vec_pretty(status)?)?;
    staged.persist(status_path(root)).context("Could not save the plugin update status")?;
    Ok(())
}

/// Whether a daily run is due at `now` (Unix seconds). A clock moved backwards counts as due.
pub fn due(status: &Status, now: i64) -> bool {
    status.checked_at.is_none_or(|at| now < at || now - at >= INTERVAL_SECS)
}

/// Match the catalog against the recorded source of an existing installation.
fn pending<'a, 'b>(list: &'a [Installed], catalog: &'b [Row]) -> impl Iterator<Item = (&'a PluginSource, &'b CatalogEntry)> {
    list.iter().filter_map(move |plugin| {
        let proof = plugin.provenance.as_ref().filter(|proof| proof.version == 1 && proof.source.commit == plugin.sha)?;
        catalog.iter().find_map(|row| {
            if row.name != plugin.name || !super::update_available(plugin, &row.entry.sha) {
                return None;
            }
            let pin = PluginSource::from_catalog(&row.entry).ok()?;
            proof.source.same_location(&pin).then_some((&proof.source, &row.entry))
        })
    })
}

/// Apply the automatic catalog updates `pending` admits — installed
/// records whose recorded provenance still matches their checkout, whose
/// pin moved, and whose catalog pin stays at the recorded source — each
/// through `install_checked` with the recorded provenance as the expected
/// source, so a record changed since the pending set was taken (or one
/// with no usable provenance) is never silently moved. This is the same
/// routing the daily automatic run uses; callers that apply pins outside
/// that run (the gateway's `update_all`) go through here instead of
/// installing catalog entries directly.
pub fn apply_pending_updates(profile: &(impl ProfileTarget + ?Sized), catalog: &[Row]) -> Result<Vec<Outcome>> {
    update_all(profile, catalog, |target, entry, previous| {
        super::install_checked(target, entry, Some(previous))
    })
}

/// A failed update leaves its existing installation in place and allows the next one to run.
fn update_all<P: ProfileTarget + ?Sized>(
    profile: &P,
    catalog: &[Row],
    install: impl Fn(&P, &CatalogEntry, &PluginSource) -> Result<Installed>,
) -> Result<Vec<Outcome>> {
    let list = installed(profile.lock_for_write()?.root)?;
    Ok(pending(&list, catalog).map(|(previous, entry)| match install(profile, entry, previous) {
        Ok(record) => Outcome::Updated { name: entry.name.clone(), from: previous.commit.clone(), to: record.sha },
        Err(error) => Outcome::Failed { name: entry.name.clone(), error: format!("{error:#}") },
    }).collect())
}

/// What the catalog address returned.
enum Fetched {
    Changed { body: Vec<u8>, etag: Option<String> },
    /// The validator matched: the cached catalog is current.
    Unchanged,
}

fn catalog_host(url: &reqwest::Url) -> bool {
    url.scheme() == "https" && url.host_str().is_some_and(|host| CATALOG_HOSTS.contains(&host))
}

async fn fetch(etag: Option<&str>) -> Result<Fetched> {
    let redirects = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() < 5 && catalog_host(attempt.url()) { attempt.follow() } else { attempt.stop() }
    });
    let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(60)).redirect(redirects).build()?;
    let mut request = client.get(CATALOG_URL);
    if let Some(etag) = etag {
        request = request.header(reqwest::header::IF_NONE_MATCH, etag);
    }
    let mut response = request.send().await?;
    if response.status() == reqwest::StatusCode::NOT_MODIFIED {
        return Ok(Fetched::Unchanged);
    }
    ensure!(response.status().is_success() && catalog_host(response.url()),
        "The plugin catalog answered {} from {}", response.status(), response.url());
    ensure!(response.content_length().is_none_or(|n| n <= MAX_LIVE_BYTES as u64), "The plugin catalog is too large");
    let etag = response.headers().get(reqwest::header::ETAG).and_then(|value| value.to_str().ok()).map(str::to_owned);
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(chunk.len() <= MAX_LIVE_BYTES - body.len(), "The plugin catalog is too large");
        body.extend_from_slice(&chunk);
    }
    Ok(Fetched::Changed { body, etag })
}

/// Keep a changed catalog, or read the cached one when it is current.
fn refreshed(root: &Path, fetched: Result<Fetched>, status: &mut Status) -> Result<Vec<Row>> {
    match fetched? {
        Fetched::Unchanged => Ok(catalog(root)),
        Fetched::Changed { body, etag } => {
            let (rows, withdrawn) = parse_live(&body)?;
            store_catalog(root, &encode(&rows)?)?;
            (status.etag, status.withdrawn) = (etag, withdrawn);
            Ok(rows.into_iter().filter(Row::runs_here).collect())
        }
    }
}

fn apply_catalog(profile: &(impl ProfileTarget + ?Sized), fetched: Result<Fetched>) -> Result<Status> {
    let write = profile.lock_for_write()?;
    let previous = status(write.root);
    let mut status = Status {
        checked_at: Some(chrono::Utc::now().timestamp()), etag: previous.etag, withdrawn: previous.withdrawn,
        ..Status::default()
    };
    let result = refreshed(write.root, fetched, &mut status);
    // Installing pins may fetch packages. Never hold the registry across it.
    drop(write);
    match result {
        Ok(rows) => {
            status.outcomes = apply_pending_updates(profile, &rows)?;
            let list = installed(profile.lock_for_write()?.root)?;
            status.outcomes.extend(status.withdrawn.iter()
                .filter(|gone| list.iter().any(|plugin| plugin.name == gone.name))
                .map(|gone| Outcome::Withdrawn { name: gone.name.clone(), reason: gone.reason.clone() }));
        }
        Err(error) => status.catalog_error = Some(format!("{error:#}")),
    }
    save_status(profile, &status)?;
    Ok(status)
}

/// Refresh the catalog and move installed plugins to its pins. Only a complete cached copy
/// can use a conditional request. Missing or older caches require a full download.
pub async fn run(profile: impl ProfileTarget + Clone + Send + 'static) -> Result<Status> {
    run_with_fetch(profile, async |etag| fetch(etag.as_deref()).await).await
}

async fn run_with_fetch(
    profile: impl ProfileTarget + Clone + Send + 'static,
    fetch_catalog: impl std::ops::AsyncFnOnce(Option<String>) -> Result<Fetched>,
) -> Result<Status> {
    // The desktop and gateway can refresh one profile concurrently. Hold the
    // lease from reading the validator through applying the corresponding pins.
    let target = profile.clone();
    let lock = tokio::task::spawn_blocking(move || -> Result<_> {
        let write = target.lock_for_write()?;
        let directory = dir(write.root);
        fs::create_dir_all(&directory)?;
        Ok(fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(directory.join("catalog-refresh.lock"))?)
    })
    .await?
    .context("Could not open the plugin catalog refresh lock")?;
    loop {
        match fs2::FileExt::try_lock_exclusive(&lock) {
            Ok(()) => break,
            Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            Err(error) => return Err(error).context("Could not lock the plugin catalog refresh"),
        }
    }

    // An unchanged answer would leave an older cache without default flags indefinitely.
    let target = profile.clone();
    let etag = tokio::task::spawn_blocking(move || -> Result<_> {
        let write = target.lock_for_write()?;
        Ok(if cached(write.root).is_some_and(|table| table.has_defaults) { status(write.root).etag } else { None })
    }).await??;
    let fetched = fetch_catalog(etag).await;
    tokio::task::spawn_blocking(move || {
        // The lease stays with the writer if its caller cancels during installation.
        let _lock = lock;
        apply_catalog(&profile, fetched)
    })
    .await?
}

/// One plain sentence for a notification, or `None` when nothing changed.
pub fn summary(outcomes: &[Outcome]) -> Option<String> {
    let updated: Vec<&str> = outcomes.iter().filter_map(|o| match o { Outcome::Updated { name, .. } => Some(name.as_str()), _ => None }).collect();
    let failed: Vec<&str> = outcomes.iter().filter_map(|o| match o { Outcome::Failed { name, .. } => Some(name.as_str()), _ => None }).collect();
    let plural = |n: usize| if n == 1 { "" } else { "s" };
    let changes = match (updated.is_empty(), failed.is_empty()) {
        (true, true) => None,
        (false, true) => Some(format!("Updated {} plugin{}: {}", updated.len(), plural(updated.len()), updated.join(", "))),
        (true, false) => Some(format!("Could not update {}", failed.join(", "))),
        (false, false) => Some(format!("Updated {}; could not update {}", updated.join(", "), failed.join(", "))),
    };
    let withdrawn = outcomes.iter().filter_map(|o| match o {
        Outcome::Withdrawn { name, reason } if reason.is_empty() => Some(format!("{name} was withdrawn from the plugin catalog")),
        Outcome::Withdrawn { name, reason } => Some(format!("{name} was withdrawn from the plugin catalog: {reason}")),
        _ => None,
    });
    let lines: Vec<String> = changes.into_iter().chain(withdrawn).collect();
    (!lines.is_empty()).then(|| lines.join(". "))
}

/// The `apify` plugin's published commit. This is catalog data, not a credential: the revision
/// `plugin-catalog/apify.yaml` pins. Named once because Gitleaks reads an inline 40-hex literal
/// next to a plugin name as a generic API key.
#[cfg(test)]
const APIFY_COMMIT: &str = "f67023a651097ed00576282b8bd4571897b28bdf";

#[cfg(test)]
mod catalog_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::GzEncoder};
    use std::io::Write;

    fn gz(rows: Value) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(rows.to_string().as_bytes()).unwrap();
        encoder.finish().unwrap()
    }
    fn sha(c: char) -> String { std::iter::repeat_n(c, 40).collect() }
    fn record(name: &str, sha: &str, enabled: bool) -> Installed {
        let source = PluginSource { repository: "https://github.com/a/b".into(), commit: sha.into(), subdir: String::new() };
        let provenance = super::super::PluginProvenance {
            version: 1, source, checkout_sha256: String::new(), python_requirements: Vec::new(), python_packages_sha256: None,
        };
        Installed { name: name.into(), title: name.into(), sha: sha.into(), enabled, provenance: Some(provenance), ..Default::default() }
    }
    fn write_installed(root: &Path, list: &[Installed]) {
        fs::create_dir_all(dir(root)).unwrap();
        fs::write(super::super::index(root), serde_json::to_vec(list).unwrap()).unwrap();
    }

    /// The bundled rows a profile on this system is offered.
    fn offered_here() -> Vec<Row> { bundled().into_iter().filter(Row::runs_here).collect() }

    #[test]
    fn the_bundled_catalog_parses() {
        assert!(!bundled().is_empty());
    }

    #[test]
    fn rows_without_an_exact_pin_or_https_repository_are_dropped() {
        let rows = parse(&gz(serde_json::json!([
            ["good", "", "", "", "Good", "https://github.com/a/b", sha('a'), ""],
            ["branch", "", "", "", "", "https://github.com/a/b", "main", ""],
            ["plain", "", "", "", "", "http://github.com/a/b", sha('b'), ""],
            ["../escape", "", "", "", "", "https://github.com/a/b", sha('c'), ""],
        ]))).unwrap();
        assert_eq!(rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["good"]);
        assert!(parse(b"not gzip").is_err());
        assert!(parse(&gz(serde_json::json!([]))).is_err(), "an empty catalog never replaces the cached one");
    }

    #[test]
    fn a_catalog_default_is_an_official_or_verified_true_flag_and_survives_the_cache() {
        let (rows, _) = parse_live(&live(serde_json::json!([
            {"name": "shipped", "repo": "https://github.com/a/b", "sha": sha('a'), "tier": "official", "default": true},
            {"name": "verified-default", "repo": "https://github.com/a/b", "sha": sha('b'), "tier": "verified", "default": true},
            {"name": "community-default", "repo": "https://github.com/a/b", "sha": sha('c'), "tier": "community", "default": true},
            {"name": "untiered-default", "repo": "https://github.com/a/b", "sha": sha('d'), "default": true},
            {"name": "version-gated", "repo": "https://github.com/a/b", "sha": sha('e'), "tier": "official", "default": ">=1.0.0"},
            {"name": "optional", "repo": "https://github.com/a/b", "sha": sha('f'), "tier": "official", "default": false},
            {"name": "plain", "repo": "https://github.com/a/b", "sha": sha('0')},
        ]), serde_json::json!([]))).unwrap();
        let defaults: Vec<&str> = rows.iter().filter(|row| row.default).map(|row| row.name.as_str()).collect();
        assert_eq!(defaults, ["shipped", "verified-default"], "only official or verified entries marked default: true");

        let home = tempfile::tempdir().unwrap();
        let body = live(serde_json::json!([
            {"name": "shipped", "repo": "https://github.com/a/b", "sha": sha('a'), "tier": "official", "default": true},
            {"name": "community-default", "repo": "https://github.com/a/b", "sha": sha('c'), "tier": "community", "default": true},
        ]), serde_json::json!([]));
        apply_catalog(home.path(), Ok(Fetched::Changed { body, etag: None })).unwrap();
        let cached = catalog(home.path());
        assert!(cached.iter().find(|row| row.name == "shipped").unwrap().default, "the cache keeps the default flag");
        assert!(!cached.iter().find(|row| row.name == "community-default").unwrap().default);
    }

    #[tokio::test]
    async fn a_cache_without_defaults_keeps_installed_controls_after_a_failed_refresh() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        let name = "offline-only";
        assert!(!offered_here().iter().any(|row| row.name == name));
        let older = gz(serde_json::json!([
            [name, "", "", "", "Offline only", "https://github.com/a/b", sha('a'), "", []],
        ]));
        store_catalog(root, &older).unwrap();
        save_status(root, &Status { etag: Some("\"old\"".into()), ..Status::default() }).unwrap();
        write_installed(root, &[record(name, &sha('a'), true)]);
        fs::create_dir_all(dir(root).join(name)).unwrap();
        let before = catalog(root);
        assert_eq!(before.len(), 1);
        assert_eq!(before[0].name, name);
        assert!(!before[0].default);

        let failed = run_with_fetch(root.to_owned(), async |etag| {
            assert_eq!(etag, None, "the next request needs the full catalog");
            Err(anyhow::anyhow!("offline"))
        }).await.unwrap();
        assert!(failed.catalog_error.is_some());
        let rows = catalog(root);
        assert_eq!(rows, before);
        assert!(installed(root).unwrap()[0].enabled);
        super::super::set_enabled(root, &rows[0].name, false).unwrap();
        assert!(!installed(root).unwrap()[0].enabled);
        super::super::uninstall(root, &rows[0].name).unwrap();
        assert!(installed(root).unwrap().is_empty());
        assert!(!dir(root).join(name).exists());

        let body = live(serde_json::json!([{
            "name": name, "repo": "https://github.com/a/b", "sha": sha('a'), "tier": "verified", "default": true
        }]), serde_json::json!([]));
        let recovered = run_with_fetch(root.to_owned(), async move |etag| {
            assert_eq!(etag, None, "a failed request must not revive the old validator");
            Ok(Fetched::Changed { body, etag: Some("\"new\"".into()) })
        }).await.unwrap();
        assert_eq!(recovered.etag.as_deref(), Some("\"new\""));
        assert!(catalog(root)[0].default);
    }

    #[test]
    fn a_fetched_catalog_replaces_the_bundled_one_only_when_it_parses() {
        let home = tempfile::tempdir().unwrap();
        assert!(store_catalog(home.path(), b"broken").is_err());
        assert_eq!(catalog(home.path()), offered_here());
        let fetched = gz(serde_json::json!([["notes", "", "", "", "Notes", "https://github.com/a/b", sha('d'), "", [], false]]));
        store_catalog(home.path(), &fetched).unwrap();
        assert_eq!(catalog(home.path())[0].entry.sha, sha('d'));
    }

    #[test]
    fn only_installed_plugins_whose_pin_moved_are_updated_and_one_failure_does_not_stop_the_rest() {
        let home = tempfile::tempdir().unwrap();
        let legacy = Installed { provenance: None, ..record("legacy", &sha('1'), true) };
        write_installed(home.path(), &[
            record("same", &sha('1'), true), record("moved", &sha('1'), false),
            record("broken", &sha('1'), true), record("different-repo", &sha('1'), true),
            record("different-folder", &sha('1'), true), legacy,
        ]);
        let rows = parse(&gz(serde_json::json!([
            ["same", "", "", "", "", "https://github.com/a/b", sha('1'), ""],
            ["moved", "", "", "", "", "https://github.com/a/b", sha('2'), ""],
            ["broken", "", "", "", "", "https://github.com/a/b", sha('3'), ""],
            ["not-installed", "", "", "", "", "https://github.com/a/b", sha('4'), ""],
            ["different-repo", "", "", "", "", "https://github.com/b/a", sha('4'), ""],
            ["different-folder", "", "", "", "", "https://github.com/a/b", sha('4'), "other"],
            ["legacy", "", "", "", "", "https://github.com/a/b", sha('4'), ""],
        ]))).unwrap();
        let outcomes = update_all(home.path(), &rows, |_, entry, previous| {
            assert_eq!(previous.commit, sha('1'));
            ensure!(entry.name != "broken", "clone failed");
            Ok(record(&entry.name, &entry.sha, false))
        }).unwrap();
        assert_eq!(outcomes, [
            Outcome::Updated { name: "moved".into(), from: sha('1'), to: sha('2') },
            Outcome::Failed { name: "broken".into(), error: "clone failed".into() },
        ]);
        assert_eq!(summary(&outcomes).unwrap(), "Updated moved; could not update broken");
        assert_eq!(summary(&[]), None);
    }

    #[test]
    fn a_failed_catalog_refresh_preserves_the_cache_without_applying_its_pins() {
        let home = tempfile::tempdir().unwrap();
        let installed = record("notes", &sha('2'), true);
        write_installed(home.path(), std::slice::from_ref(&installed));
        let stale = gz(serde_json::json!([["notes", "", "", "", "Notes", "https://github.com/a/b", sha('1'), "", [], false]]));
        store_catalog(home.path(), &stale).unwrap();

        let status = apply_catalog(home.path(), Ok(Fetched::Changed { body: b"invalid latest catalog".to_vec(), etag: None })).unwrap();

        assert!(status.catalog_error.is_some());
        assert!(status.outcomes.is_empty());
        assert_eq!(super::installed(home.path()).unwrap(), [installed]);
        assert_eq!(catalog(home.path())[0].entry.sha, sha('1'));
    }

    fn live(entries: Value, removed: Value) -> Vec<u8> {
        serde_json::json!({"generated_at": "2026-12-03T00:00:00Z", "entries": entries, "removed": removed}).to_string().into_bytes()
    }

    #[test]
    fn catalog_ids_with_underscores_are_offered_and_updated_exactly() {
        let (live_rows, _) = parse_live(&live(serde_json::json!([
            {"name": "hermes_otel", "repo": "https://github.com/a/b", "sha": sha('a')},
            {"name": "hermes-otel", "repo": "https://github.com/a/c", "sha": sha('b')},
            {"name": "_hidden", "repo": "https://github.com/a/d", "sha": sha('c')},
        ]), serde_json::json!([]))).unwrap();
        assert_eq!(live_rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["hermes_otel", "hermes-otel"]);
        let bundled_rows = parse(&gz(serde_json::json!([
            ["hermes_otel", "", "", "", "", "https://github.com/a/b", sha('2'), ""],
            ["hermes-otel", "", "", "", "", "https://github.com/a/b", sha('1'), ""],
        ]))).unwrap();
        assert_eq!(bundled_rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["hermes_otel", "hermes-otel"]);

        let home = tempfile::tempdir().unwrap();
        write_installed(home.path(), &[record("hermes_otel", &sha('1'), true), record("hermes-otel", &sha('1'), true)]);
        let outcomes = update_all(home.path(), &bundled_rows, |_, entry, _| Ok(record(&entry.name, &entry.sha, true))).unwrap();
        assert_eq!(outcomes, [Outcome::Updated { name: "hermes_otel".into(), from: sha('1'), to: sha('2') }],
            "only the ID whose pin moved is updated; its hyphenated twin is a different plugin");
    }

    #[test]
    fn malformed_withdrawals_preserve_the_last_good_catalog_and_validator() {
        let home = tempfile::tempdir().unwrap();
        let entries = serde_json::json!([{"name":"kept","repo":"https://github.com/a/b","sha":sha('a')}]);
        let initial = apply_catalog(home.path(), Ok(Fetched::Changed {
            body: live(entries, serde_json::json!([{"name":"retired"}])),
            etag: Some("previous".into()),
        })).unwrap();
        assert_eq!(initial.catalog_error, None);
        assert_eq!(initial.withdrawn[0].name, "retired");
        let previous = std::fs::read(cache(home.path())).unwrap();
        for removed in [
            serde_json::json!(null),
            serde_json::json!({"name":"retired"}),
            serde_json::json!([["retired","reason"]]),
            serde_json::json!([{"name":"other"},{"name":"retired","reason":{"private-marker":true}}]),
            serde_json::json!([{"reason":"missing name"}]),
            serde_json::json!([{"name":""}]),
            serde_json::json!([{"name":"retired "}]),
            serde_json::json!([{"name":"retired\u{0}"}]),
        ] {
            let entries = serde_json::json!([{"name":"retired","repo":"https://github.com/a/b","sha":sha('b')}]);
            let failed = apply_catalog(home.path(), Ok(Fetched::Changed {
                body: live(entries, removed), etag: Some("bad".into()),
            })).unwrap();
            assert!(!failed.catalog_error.as_deref().unwrap().contains("private-marker"));
            assert!(failed.outcomes.is_empty());
            assert_eq!(failed.etag, initial.etag);
            assert_eq!(failed.withdrawn, initial.withdrawn);
            assert_eq!(std::fs::read(cache(home.path())).unwrap(), previous);
        }
    }

    #[test]
    fn absent_and_empty_withdrawal_lists_remain_valid() {
        let entries = serde_json::json!([{"name":"kept","repo":"https://github.com/a/b","sha":sha('a')}]);
        let legacy = serde_json::json!({"entries":entries}).to_string().into_bytes();
        for body in [legacy, live(entries, serde_json::json!([]))] {
            let (rows, withdrawn) = parse_live(&body).unwrap();
            assert_eq!(rows[0].name, "kept");
            assert!(withdrawn.is_empty());
        }
    }

    #[test]
    fn the_published_catalog_keeps_every_system_and_drops_hidden_and_withdrawn_plugins() {
        let elsewhere = if host_platform() == "windows" { "linux" } else { "windows" };
        let (rows, withdrawn) = parse_live(&live(serde_json::json!([
            {"name": "notes", "repo": "https://github.com/a/b", "sha": sha('a'), "description": "Notes", "category": "tools",
             "docs_url": "https://github.com/a/b/tree/main/notes", "subdir": "notes", "platforms": [host_platform()]},
            {"name": "untitled", "repo": "https://github.com/a/c", "sha": sha('b')},
            {"name": "hidden", "repo": "https://github.com/a/d", "sha": sha('c'), "hidden": true},
            {"name": "elsewhere", "repo": "https://github.com/a/e", "sha": sha('d'), "platforms": [elsewhere]},
            {"name": "renamed", "repo": "https://github.com/a/f", "sha": sha('e')},
            {"name": "unpinned", "repo": "https://github.com/a/g", "sha": "main"},
            {"repo": "https://github.com/a/h"},
            {"name": "malformed", "repo": "https://github.com/a/i", "sha": sha('f'), "platforms": [7]},
            {"name": "unlisted", "repo": "https://github.com/a/j", "sha": sha('0'), "platforms": []},
        ]), serde_json::json!([{"name": "renamed", "reason": "Install notes instead.", "date": "2026-11-19"}]))).unwrap();
        assert_eq!(rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["notes", "untitled", "elsewhere", "malformed", "unlisted"],
            "rows for other systems are kept, so a cache moved to another system still has its plugins");
        let here: Vec<&str> = rows.iter().filter(|row| row.runs_here()).map(|row| row.name.as_str()).collect();
        assert_eq!(here, ["notes", "untitled", "unlisted"], "a malformed restriction is still a restriction; an empty list is none");
        assert_eq!((rows[0].url.as_str(), rows[0].entry.subdir.as_str()), ("https://github.com/a/b/tree/main/notes", "notes"));
        assert_eq!((rows[1].entry.title.as_str(), rows[1].url.as_str()), ("untitled", "https://github.com/a/c"));
        assert_eq!(withdrawn, [Withdrawn { name: "renamed".into(), reason: "Install notes instead.".into() }]);
        assert!(parse_live(b"<html>").is_err());
        assert!(parse_live(&live(serde_json::json!([]), serde_json::json!([]))).is_err(), "an empty catalog never replaces the cached one");
    }

    #[test]
    fn review_rejects_an_unusable_cache_instead_of_falling_back_to_bundled_pins() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        let fresh = catalog_for_review(root).unwrap();
        assert!(!fresh.is_empty());
        fs::create_dir_all(dir(root)).unwrap();
        let legacy = gz(serde_json::json!([["notes", "", "", "", "", "https://github.com/a/b", sha('a'), ""]]));
        for bytes in [b"broken private data".to_vec(), legacy] {
            fs::write(cache(root), &bytes).unwrap();
            assert!(catalog_for_review(root).is_err());
            assert_eq!(catalog(root), fresh);
            assert_eq!(fs::read(cache(root)).unwrap(), bytes);
        }
        fs::remove_file(cache(root)).unwrap();
        fs::create_dir(cache(root)).unwrap();
        assert!(catalog_for_review(root).is_err());
        assert_eq!(catalog(root), fresh);
    }

    #[test]
    #[cfg(unix)]
    fn review_does_not_follow_links_or_treat_dangling_links_as_fresh_history() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        let other = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(other.path(), dir(root)).unwrap();
        assert!(catalog_for_review(root).is_err());
        fs::remove_file(dir(root)).unwrap();
        fs::create_dir_all(dir(root)).unwrap();
        let target = root.join("another-profile");
        for path in [cache(root), status_path(root)] {
            std::os::unix::fs::symlink(&target, &path).unwrap();
            assert!(catalog_for_review(root).is_err());
            let data = if path == cache(root) { encode(&bundled()[..1]).unwrap() } else { b"{}".to_vec() };
            fs::write(&target, &data).unwrap();
            assert!(catalog_for_review(root).is_err());
            assert_eq!(fs::read(&target).unwrap(), data);
            fs::remove_file(&path).unwrap();
            fs::remove_file(&target).unwrap();
        }
    }

    #[test]
    fn review_rejects_metadata_errors_other_than_not_found() {
        // An embedded NUL gives a deterministic lookup error even as an administrator.
        let invalid = Path::new("bad\0profile");
        assert!(review_record(invalid).is_err());
        assert!(catalog_for_review(invalid).is_err());
    }

    #[test]
    fn review_bounds_both_cached_records_before_parsing() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        fs::create_dir_all(dir(root)).unwrap();
        for path in [cache(root), status_path(root)] {
            let record = fs::File::create(&path).unwrap();
            record.set_len(MAX_LIVE_BYTES as u64).unwrap();
            assert_eq!(review_record(&path).unwrap().unwrap().len(), MAX_LIVE_BYTES);
            record.set_len(MAX_LIVE_BYTES as u64 + 1).unwrap();
            drop(record);
            assert!(catalog_for_review(root).unwrap_err().to_string().contains("too large"));
            fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn a_growing_record_stops_at_the_first_excess_byte() {
        use std::io::Read;
        let mut record = std::io::repeat(0).take(MAX_LIVE_BYTES as u64 + 2);
        assert!(read_record_bytes(&mut record).unwrap_err().to_string().contains("too large"));
        assert_eq!(record.limit(), 1);
    }

    #[test]
    fn review_uses_cached_platform_rows_even_before_the_default_flag_was_added() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        fs::create_dir_all(dir(root)).unwrap();
        fs::write(cache(root), gz(serde_json::json!([
            ["notes", "", "", "", "", "https://github.com/a/b", sha('b'), "", [host_platform()]],
            ["other", "", "", "", "", "https://github.com/a/c", sha('c'), "", ["elsewhere"]]
        ]))).unwrap();
        let rows = catalog_for_review(root).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].entry.sha, sha('b'));
    }

    #[test]
    fn review_distinguishes_a_new_profile_from_unreadable_withdrawal_records() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        let fresh = catalog_for_review(root).unwrap();
        assert!(!fresh.is_empty());
        let hidden = fresh[0].name.clone();
        let record = Status {
            withdrawn: vec![Withdrawn { name: hidden.clone(), reason: String::new() }],
            ..Default::default()
        };
        save_status(root, &record).unwrap();
        assert_eq!(status(root), record);
        assert!(!catalog_for_review(root).unwrap().iter().any(|row| row.name == hidden));
        fs::write(status_path(root), "{").unwrap();
        assert!(catalog_for_review(root).is_err());
        assert_eq!(status(root), Status::default());
        assert_eq!(catalog(root), fresh);
        // An I/O error must not look like a profile without a status file.
        fs::remove_file(status_path(root)).unwrap();
        fs::create_dir(status_path(root)).unwrap();
        assert!(catalog_for_review(root).is_err());
        assert!(status_path(root).is_dir());
    }

    #[test]
    fn a_published_catalog_adds_new_plugins_and_an_unchanged_one_keeps_the_cache() {
        let home = tempfile::tempdir().unwrap();
        let body = live(serde_json::json!([{"name": "brand-new", "repo": "https://github.com/a/b", "sha": sha('a'), "title": "Brand new"}]), serde_json::json!([]));
        let status = apply_catalog(home.path(), Ok(Fetched::Changed { body, etag: Some("\"v1\"".into()) })).unwrap();
        assert_eq!((status.catalog_error, status.etag.as_deref()), (None, Some("\"v1\"")));
        assert_eq!(catalog(home.path()).iter().map(|r| r.entry.title.as_str()).collect::<Vec<_>>(), ["Brand new"]);

        let status = apply_catalog(home.path(), Ok(Fetched::Unchanged)).unwrap();
        assert_eq!((status.catalog_error, status.etag.as_deref()), (None, Some("\"v1\"")));
        assert_eq!(catalog(home.path())[0].name, "brand-new");
    }

    #[tokio::test]
    async fn a_refresh_checks_identity_before_starting_and_after_success_or_failure() {
        use crate::plugins::profile_tests::NamedProfile;

        for success in [true, false] {
            let temp = tempfile::tempdir().unwrap();
            let profile = NamedProfile::open(temp.path());
            let home = temp.path().join("profiles/work");
            let result = run_with_fetch(profile.clone(), async |_| {
                profile.replace();
                ensure!(success, "offline");
                let entries = serde_json::json!([{"name":"notes","repo":"https://github.com/a/b","sha":sha('a')}]);
                Ok(Fetched::Changed { body: live(entries, serde_json::json!([])), etag: None })
            }).await;
            assert!(format!("{:#}", result.unwrap_err()).contains("created again"));
            assert!(!cache(&home).exists());
            assert!(!status_path(&home).exists());

            // The replacement has no plugin store. Even the refresh lease
            // must be preceded by an identity check.
            fs::remove_dir_all(dir(&home)).unwrap();
            assert!(run(profile.clone()).await.is_err());
            let result = run_with_fetch(profile, async |_| panic!("stale refresh fetched")).await;
            assert!(result.is_err());
            assert!(!dir(&home).exists());
        }
    }

    #[tokio::test]
    async fn overlapping_catalog_refreshes_use_the_latest_validator() {
        use std::time::Duration;
        use tokio::sync::oneshot;

        let home = tempfile::tempdir().unwrap();
        let root = home.path().to_owned();
        let (started, first_is_fetching) = oneshot::channel();
        let (release, wait_for_release) = oneshot::channel();
        let first = tokio::spawn(async move {
            run_with_fetch(root, async move |etag| {
                assert_eq!(etag, None);
                started.send(()).unwrap();
                wait_for_release.await.unwrap();
                let body = live(
                    serde_json::json!([{"name":"notes","repo":"https://github.com/a/b","sha":sha('a')}]),
                    serde_json::json!([]),
                );
                Ok(Fetched::Changed { body, etag: Some("\"v1\"".into()) })
            })
            .await
            .unwrap()
        });
        tokio::time::timeout(Duration::from_secs(10), first_is_fetching)
            .await.unwrap().unwrap();

        let mut second = Box::pin(run_with_fetch(home.path().to_owned(), async |etag| {
            assert_eq!(etag.as_deref(), Some("\"v1\""));
            let body = live(
                serde_json::json!([{"name":"notes","repo":"https://github.com/a/b","sha":sha('b')}]),
                serde_json::json!([]),
            );
            Ok(Fetched::Changed { body, etag: Some("\"v2\"".into()) })
        }));
        assert!(tokio::time::timeout(Duration::from_millis(200), &mut second).await.is_err());
        release.send(()).unwrap();
        let first = tokio::time::timeout(Duration::from_secs(10), first)
            .await.unwrap().unwrap();
        let second = tokio::time::timeout(Duration::from_secs(10), second)
            .await.unwrap().unwrap();
        assert_eq!(first.etag.as_deref(), Some("\"v1\""));
        assert_eq!(second.etag.as_deref(), Some("\"v2\""));
        assert_eq!(catalog(home.path())[0].entry.sha, sha('b'));
        assert_eq!(status(home.path()).etag.as_deref(), Some("\"v2\""));
    }

    #[test]
    fn an_installed_plugin_the_catalog_withdrew_is_reported_and_no_longer_offered() {
        let home = tempfile::tempdir().unwrap();
        let bundled_name = bundled()[0].name.clone();
        write_installed(home.path(), &[record(&bundled_name, &sha('1'), true)]);
        let body = live(serde_json::json!([{"name": "kept", "repo": "https://github.com/a/b", "sha": sha('a')}]),
            serde_json::json!([{"name": bundled_name, "reason": "Folded into kept."}]));
        let status = apply_catalog(home.path(), Ok(Fetched::Changed { body, etag: None })).unwrap();
        assert_eq!(status.outcomes, [Outcome::Withdrawn { name: bundled_name.clone(), reason: "Folded into kept.".into() }]);
        assert_eq!(summary(&status.outcomes).unwrap(), format!("{bundled_name} was withdrawn from the plugin catalog: Folded into kept."));
        assert_eq!(super::installed(home.path()).unwrap().len(), 1, "a withdrawn plugin is reported, not removed");

        fs::remove_file(cache(home.path())).unwrap();
        assert!(catalog(home.path()).iter().all(|row| row.name != bundled_name), "the bundled copy is filtered too");
    }

    #[test]
    fn a_run_is_due_once_a_day() {
        let now = 1_800_000_000;
        assert!(due(&Status::default(), now));
        let ran = Status { checked_at: Some(now), ..Default::default() };
        assert!(!due(&ran, now + INTERVAL_SECS - 1));
        assert!(due(&ran, now + INTERVAL_SECS));
        assert!(due(&ran, now - 60), "a clock set back does not stall updates");
    }

    /// Maintenance: rebuild the bundled snapshot from a downloaded catalog. Every system's plugins
    /// stay in, because the bundled copy has to serve a fresh profile on macOS, Windows and Linux.
    #[test]
    #[ignore]
    fn refresh_the_bundled_catalog_from_a_download() {
        let body = fs::read(std::env::var("MERCURY_CATALOG_JSON").unwrap()).unwrap();
        let out = std::env::var("MERCURY_CATALOG_ASSET").unwrap();
        let (rows, _) = parse_live(&body).unwrap();
        let gz = encode(&rows).unwrap();
        fs::write(&out, &gz).unwrap();
        println!("rows={} bytes={} generated_at={}", rows.len(), gz.len(), serde_json::from_slice::<Value>(&body).unwrap()["generated_at"]);
    }

    /// The bundled snapshot records each plugin's systems, so a fresh profile is offered only the
    /// plugins that run here (#248): DS4 and CtrlAll are macOS-only, Frame runs on Linux and macOS.
    #[test]
    fn a_fresh_profile_is_offered_only_the_bundled_plugins_that_run_here() {
        let home = tempfile::tempdir().unwrap();
        let offered: Vec<String> = catalog(home.path()).into_iter().map(|row| row.name).collect();
        let has = |name: &str| offered.iter().any(|n| n == name);
        let snapshot = bundled();
        let systems = |name: &str| snapshot.iter().find(|row| row.name == name).unwrap_or_else(|| panic!("{name} is bundled")).platforms.clone();
        assert_eq!(systems("ds4"), ["macos"]);
        assert_eq!(systems("ctrlall"), ["macos"]);
        assert_eq!(systems("frame"), ["linux", "macos"]);
        let (ds4, ctrlall, frame) = match host_platform() { "macos" => (true, true, true), "linux" => (false, false, true), _ => (false, false, false) };
        assert_eq!((has("ds4"), has("ctrlall"), has("frame")), (ds4, ctrlall, frame), "on {}", host_platform());
        assert!(has("hermes-memory-wiki"), "an unrestricted plugin is offered everywhere");
        assert!(snapshot.iter().filter(|row| !row.runs_here()).all(|row| !has(&row.name)));
    }

    /// A cached catalog keeps its platforms and takes precedence over the snapshot; a malformed
    /// declaration in it is still a restriction.
    #[test]
    fn a_cached_catalog_keeps_its_platforms() {
        let home = tempfile::tempdir().unwrap();
        let elsewhere = if host_platform() == "windows" { "linux" } else { "windows" };
        let row = |name: &str, systems: &[&str]| Row {
            name: name.into(), url: "https://github.com/a/b".into(), platforms: systems.iter().map(|s| (*s).to_owned()).collect(),
            entry: CatalogEntry { name: name.into(), title: name.into(), repo: "https://github.com/a/b".into(), sha: sha('a'), subdir: String::new() },
            ..Default::default()
        };
        let rows = vec![row("here", &[host_platform()]), row("away", &[elsewhere]), row("anywhere", &[])];
        let packed = encode(&rows).unwrap();
        assert_eq!(parse(&packed).unwrap(), rows, "the cache round-trips each row's systems");
        store_catalog(home.path(), &packed).unwrap();
        let offered: Vec<String> = catalog(home.path()).into_iter().map(|row| row.name).collect();
        assert_eq!(offered, ["here", "anywhere"]);

        let malformed = gz(serde_json::json!([
            ["number", "", "", "", "N", "https://github.com/a/b", sha('b'), "", [7], false],
            ["text", "", "", "", "T", "https://github.com/a/b", sha('c'), "", host_platform(), false],
            ["unlisted", "", "", "", "U", "https://github.com/a/b", sha('d'), "", [], false],
        ]));
        store_catalog(home.path(), &malformed).unwrap();
        assert_eq!(catalog(home.path()).into_iter().map(|row| row.name).collect::<Vec<_>>(), ["unlisted"]);
    }

    /// A cache written before platforms were recorded (by an older release, or on another system
    /// and carried in a profile export) is not used, and its validator is not sent, so the next
    /// refresh downloads the whole catalog instead of keeping the old selection.
    #[tokio::test]
    async fn a_cache_without_platforms_is_replaced_by_a_full_download() {
        let home = tempfile::tempdir().unwrap();
        let older = gz(serde_json::json!([["macos-only", "", "", "", "Old", "https://github.com/a/b", sha('b'), ""]]));
        store_catalog(home.path(), &older).unwrap();
        save_status(home.path(), &Status { etag: Some("\"old\"".into()), ..Status::default() }).unwrap();
        assert_eq!(catalog(home.path()), offered_here(), "the bundled catalog stands in");

        let body = live(serde_json::json!([{"name": "notes", "repo": "https://github.com/a/b", "sha": sha('a')}]), serde_json::json!([]));
        let status = run_with_fetch(home.path().to_owned(), async move |etag| {
            assert_eq!(etag, None, "an unusable cache never asks for an unchanged answer");
            Ok(Fetched::Changed { body, etag: Some("\"new\"".into()) })
        }).await.unwrap();
        assert_eq!(status.etag.as_deref(), Some("\"new\""));
        assert_eq!(catalog(home.path()).into_iter().map(|row| row.name).collect::<Vec<_>>(), ["notes"]);
    }

    /// A profile that has never fetched still sees the snapshot's pins, and a fetch that works
    /// afterwards replaces them.
    #[test]
    fn a_fresh_profile_reads_the_bundled_pins_until_a_fetch_takes_precedence() {
        let home = tempfile::tempdir().unwrap();
        assert!(!cache(home.path()).exists());

        let status = apply_catalog(home.path(), Err(anyhow::anyhow!("no network"))).unwrap();
        assert!(status.catalog_error.is_some(), "a failed refresh is reported, not hidden");
        let rows = catalog(home.path());
        assert_eq!(rows.len(), offered_here().len(), "the bundled catalog is the fallback");
        let memory = rows.iter().find(|row| row.name == "hermes-memory-wiki").expect("the refreshed pin is readable");
        assert_eq!(memory.entry.sha, "a2cd37a61a887b9f82125be046bb7e096e349610");
        let apify = rows.iter().find(|row| row.name == "apify").expect("a pin that moved with the refresh is readable");
        assert_eq!(apify.entry.sha, APIFY_COMMIT);
        assert!(rows.iter().any(|row| row.name == "cube-memory"), "an entry published with the refresh is readable");

        let body = live(serde_json::json!([
            {"name": "hermes-memory-wiki", "repo": "https://github.com/NousResearch/hermes-official-plugins", "sha": sha('a'), "subdir": "memory-wiki"},
        ]), serde_json::json!([]));
        let status = apply_catalog(home.path(), Ok(Fetched::Changed { body, etag: Some("\"v1\"".into()) })).unwrap();
        assert_eq!(status.catalog_error, None);
        assert_eq!(catalog(home.path())[0].entry.sha, sha('a'), "a later fetch outranks the snapshot");
    }

    /// The refreshed pins go through the same provenance door as before: an installation that
    /// knows which repository and folder it came from moves, one that does not stays put.
    #[test]
    fn an_installed_plugin_follows_the_refreshed_bundled_pin_through_provenance() {
        let home = tempfile::tempdir().unwrap();
        let old_pin = sha('0');
        let row = bundled().into_iter().find(|row| row.name == "hermes-memory-wiki").expect("memory wiki is bundled");
        let source = PluginSource::from_catalog(&CatalogEntry { sha: old_pin.clone(), ..row.entry }).unwrap();
        assert!(source.repository.ends_with("hermes-official-plugins"), "the recorded source is the catalog's own");
        let provenance = super::super::PluginProvenance {
            version: 1, source, checkout_sha256: String::new(), python_requirements: Vec::new(), python_packages_sha256: None,
        };
        let mut installed_memory = record("hermes-memory-wiki", &old_pin, false);
        installed_memory.provenance = Some(provenance);
        let mut unproven = record("bubblewrap", &old_pin, true);
        unproven.provenance = None;
        write_installed(home.path(), &[installed_memory, unproven]);

        let outcomes = update_all(home.path(), &bundled(), |_, entry, previous| {
            assert_eq!(previous.commit, old_pin, "the update starts from the installed pin");
            assert_eq!(entry.sha, "a2cd37a61a887b9f82125be046bb7e096e349610");
            Ok(record(&entry.name, &entry.sha, false))
        }).unwrap();

        assert_eq!(outcomes, [Outcome::Updated {
            name: "hermes-memory-wiki".into(), from: old_pin,
            to: "a2cd37a61a887b9f82125be046bb7e096e349610".into(),
        }], "only the installation with matching provenance moves");
    }
}
