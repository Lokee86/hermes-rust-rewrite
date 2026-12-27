//! Agent distributions: one profile's authored content shipped as a repository.
//!
//! A directory is a distribution when its root holds `distribution.yaml`. Installing copies the
//! distribution-owned paths into a new profile, and updating refreshes them in place. The
//! installer's own data is never written from a distribution: sessions, memories, logs,
//! workspaces and every credential store stay as that profile has them, a configuration the
//! operator has tuned is kept unless they ask for the author's copy, and a replaced skill folder
//! keeps the credential stores the operator put inside it. A protected name is compared without
//! regard to case, because a case-insensitive filesystem cannot tell two spellings apart, and the
//! profile's identity is the installer's own file, never the distribution's.

use crate::Library;
use anyhow::{Context, Result, bail, ensure};
use mercury_engine::cron::Job;
use mercury_engine::managed_skills::{FileEdit, Operation, ProposalOrigin, ProposalSource, SkillAction, Store};
use crate::native_backup::sha256;
use mercury_engine::profile_home::IDENTITY_FILE;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

/// The manifest that marks a directory as a distribution and describes what it ships.
pub const MANIFEST_FILE: &str = "distribution.yaml";
/// The authored roots a distribution owns when its manifest names none.
pub const DEFAULT_OWNED: [&str; 7] = ["SOUL.md", "config.yaml", "mcp.json", "skills", "cron", "distribution.yaml", ".env.template"];
/// A shipped environment template lands under this name so it never shadows a real `.env`.
pub const ENV_TEMPLATE_FILE: &str = ".env.template";
pub const ENV_EXAMPLE_FILE: &str = ".env.EXAMPLE";
/// The operator's own settings: distribution-owned, but theirs once they have edited it.
const CONFIG_FILE: &str = "config.yaml";
const SKILL_FILE: &str = "SKILL.md";
const SKILLS_ROOT: &str = "skills";
const CRON_ROOT: &str = "cron";
const CRON_STORE: &str = "jobs.json";
const DEFAULT_VERSION: &str = "0.1.0";

/// Profile-owned roots. A distribution may supply config.yaml, but the
/// operator's settings and both policy layers belong to the receiving profile.
const USER_ROOTS: [&str; 15] = [
    "agent-settings.json",
    "managed",
    "profiles",
    "memories",
    "sessions",
    "logs",
    "plans",
    "workspace",
    "home",
    "backups",
    "uploads",
    "cache",
    "local",
    "plugin-data",
    "state-snapshots",
];
/// Files that hold or guard a credential. A distribution never writes one, at any depth.
const CREDENTIAL_FILES: [&str; 5] = [".env", "auth.json", "accounts-oauth.json", ".mercury-storage-key", ".mercury-storage-key.lock"];
/// The SQLite databases a profile keeps, and the sidecars SQLite opens beside them: the write-ahead
/// log, the shared-memory index and the rollback journal. A lookalike such as `mercury.db.notes` is
/// an ordinary file a distribution may own.
const DATABASES: [&str; 2] = ["state.db", "mercury.db"];
const DATABASE_SIDECARS: [&str; 4] = ["", "-wal", "-shm", "-journal"];

/// Whether one segment names a credential store, the storage key or a database with its sidecars.
fn is_protected_file(part: &str) -> bool {
    if CREDENTIAL_FILES.iter().any(|name| names(part, name)) {
        return true;
    }
    DATABASES.iter().any(|database| {
        DATABASE_SIDECARS.iter().any(|sidecar| {
            part.len() == database.len() + sidecar.len()
                && part.get(..database.len()).is_some_and(|head| head.eq_ignore_ascii_case(database))
                && part.get(database.len()..).is_some_and(|tail| tail.eq_ignore_ascii_case(sidecar))
        })
    })
}

fn default_version() -> String {
    DEFAULT_VERSION.to_owned()
}

/// One environment variable a distribution needs from its installer.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvRequirement {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Absent means required, as in the upstream manifest.
    #[serde(default = "required_by_default")]
    pub required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
}

fn required_by_default() -> bool {
    true
}

/// `distribution.yaml`: what a distribution ships, and where it was installed from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    #[serde(default)]
    pub name: String,
    #[serde(default = "default_version")]
    pub version: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// The app version the author built against. Mercury reports it; see the module docs.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub hermes_requires: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub author: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub license: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env_requires: Vec<EnvRequirement>,
    /// The authored roots this distribution owns. Empty means [`DEFAULT_OWNED`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub distribution_owned: Vec<String>,
    /// Where the profile was installed from, so an update can pull it again.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source: String,
    /// When this profile last took a copy from `source`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub installed_at: String,
    /// Hashes of the last distributed skill files, excluding all operator-owned data.
    #[serde(default, skip_serializing_if = "Fingerprints::is_empty")]
    pub skill_files: Fingerprints,
    /// The last accepted import can lag behind the installed distribution.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub imported_skills: std::collections::BTreeMap<String, ImportedSkill>,
}

impl Manifest {
    /// Read a manifest body, refusing the shapes the installer cannot act on.
    pub fn parse(text: &str) -> Result<Self> {
        let mut manifest: Self = serde_yaml::from_str(text).context("distribution.yaml is not a valid manifest")?;
        validate_source(&manifest.source)?;
        manifest.name = manifest.name.trim().to_owned();
        ensure!(!manifest.name.is_empty(), "distribution.yaml names no distribution");
        for requirement in &mut manifest.env_requires {
            requirement.name = requirement.name.trim().to_owned();
            ensure!(!requirement.name.is_empty(), "distribution.yaml has an env_requires entry with no name");
        }
        Ok(manifest)
    }

    /// The manifest a profile holds, or `None` when the profile is not a distribution.
    pub fn read(home: &Path) -> Result<Option<Self>> {
        let path = home.join(MANIFEST_FILE);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).with_context(|| format!("Could not read {}", path.display())),
        };
        Self::parse(&text).map(Some)
    }

    /// Write the manifest beside the payload, so an interrupted install or update cannot demote a
    /// profile to "not a distribution" over a truncated file.
    fn write(&self, home: &Path) -> Result<()> {
        use std::io::Write as _;
        let body = serde_yaml::to_string(self).context("Could not render distribution.yaml")?;
        let mut file = tempfile::NamedTempFile::new_in(home)?;
        file.write_all(body.as_bytes())?;
        file.persist(home.join(MANIFEST_FILE)).context("Could not write distribution.yaml")?;
        Ok(())
    }

    /// The roots this distribution owns: what the manifest declares, or the defaults it inherits.
    pub fn owned_roots(&self) -> Vec<String> {
        let declared: Vec<String> =
            self.distribution_owned.iter().map(|path| path.trim().trim_matches('/').to_owned()).filter(|path| !path.is_empty()).collect();
        if declared.is_empty() {
            return DEFAULT_OWNED.iter().map(|root| (*root).to_owned()).collect();
        }
        declared
    }
}

/// What the ownership rules say about one site in a profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ownership {
    /// Replaced from the distribution on every install and update.
    Managed,
    /// Distribution-owned, but the operator's copy is kept once they have one.
    Overridden,
    /// The installer's own data or a credential store: never read from a distribution, never written.
    Preserved,
}

/// Whether one path segment names a given entry. The ownership rules describe one file, and a
/// case-insensitive filesystem cannot tell `CONFIG.YAML` from `config.yaml`, so every comparison
/// folds case on every platform: a protected name stays protected whatever spelling a distribution
/// ships it under.
fn names(part: &str, name: &str) -> bool {
    part.eq_ignore_ascii_case(name)
}

/// Decide a profile-relative path against the documented ownership rules. `parts` are the path's
/// segments below the profile root.
pub fn ownership(parts: &[String]) -> Ownership {
    let root = |list: &[&str]| parts.first().is_some_and(|first| list.iter().any(|name| names(first, name)));
    if parts.iter().any(|part| is_protected_file(part)) || root(&USER_ROOTS) {
        return Ownership::Preserved;
    }
    // The installer's own identity: a distribution never replaces the id minted for the profile,
    // even when its manifest claims the file.
    if parts.len() == 1 && names(&parts[0], IDENTITY_FILE) || root(&[SWAP]) {
        return Ownership::Preserved;
    }
    // A distribution owns its cron definitions, not the scheduler's own records beside them.
    if parts.len() > 1 && names(&parts[0], CRON_ROOT) {
        return if parts.len() == 2 && names(&parts[1], CRON_STORE) { Ownership::Managed } else { Ownership::Preserved };
    }
    // Root-level hidden entries under the skills root are the runtime's bookkeeping.
    if parts.len() == 2 && names(&parts[0], SKILLS_ROOT) && parts[1].starts_with('.') {
        return Ownership::Preserved;
    }
    if parts.len() == 1 && names(&parts[0], CONFIG_FILE) {
        return Ownership::Overridden;
    }
    Ownership::Managed
}

/// What an install or update changed. It carries relative paths and identifiers only, so a report can
/// be handed to a client or a log without reviewing the payload for credentials.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Report {
    pub name: String,
    pub version: String,
    pub source: String,
    /// Profile-relative paths written from the distribution.
    pub written: Vec<String>,
    /// Profile-relative paths the operator already has and the distribution does not replace.
    pub kept: Vec<String>,
    /// Locally edited files kept in preference to a conflicting distributor change.
    pub review: Vec<String>,
    /// Pending revision-bound edits for active imported copies in this profile.
    pub managed_reviews: Vec<String>,
    /// Shipped paths the installer never writes: credential stores and user data.
    pub excluded: Vec<String>,
    /// Cron job ids this install or update refreshed or added.
    pub jobs: Vec<String>,
    /// Whether `.env.EXAMPLE` was generated from the manifest's `env_requires`.
    pub env_example: bool,
}

/// A staged distribution: the directory to read from, and where it came from.
#[derive(Debug)]
struct Staged {
    root: PathBuf,
    provenance: String,
    /// Owns a clone's temporary checkout for as long as the payload is read from it.
    _clone: Option<tempfile::TempDir>,
}

/// The folder a directory distribution was installed from, spelled so it still resolves after the
/// operator's working directory changes: the canonical path, without the verbatim prefix Windows
/// canonicalization adds (`\\?\C:\...`) - it names the same folder and reads better in a manifest.
fn durable(root: &Path) -> String {
    let text = root.to_string_lossy().into_owned();
    match text.strip_prefix(r"\\?\") {
        Some(plain) if !plain.starts_with("UNC\\") => plain.to_owned(),
        _ => text,
    }
}

/// Sources travel in reports, profile listings and exported manifests. Git
/// credentials must stay in the operator's helper or SSH agent.
fn validate_source(raw: &str) -> Result<()> {
    let raw = raw.trim();
    if raw.contains("://") {
        let url = url::Url::parse(raw).context("Invalid distribution repository URL")?;
        ensure!(
            url.password().is_none() && (url.username().is_empty() || url.scheme() == "ssh"),
            "Remove credentials from the distribution source or distribution.yaml. Use a Git credential helper or SSH agent."
        );
    } else {
        // Git recognizes host:path before the first directory separator. Never
        // persist ambiguous userinfo from a shorthand remote as a local path.
        let prefix = raw.split(['/', '\\']).next().unwrap_or_default();
        if prefix.contains(':') && !Path::new(raw).is_absolute() {
            ensure!(!prefix.contains('@') || raw.starts_with("git@"),
                "Use git@host:path or an ssh:// URL without a password for the distribution source.");
        } else if !raw.starts_with("git@") && !raw.starts_with("github.com/") {
            return Ok(());
        }
    }
    ensure!(
        !raw.contains(['?', '#']) && !raw.chars().any(char::is_control),
        "Remove query strings, fragments and control characters from the distribution source or distribution.yaml."
    );
    Ok(())
}

impl Staged {
    fn resolve(raw: &str) -> Result<Self> {
        let raw = raw.trim();
        ensure!(!raw.is_empty(), "A distribution source is required");
        validate_source(raw)?;
        if is_git_source(raw) {
            return Self::clone(raw);
        }
        let root = Path::new(raw).canonicalize().with_context(|| format!("No directory at {raw}"))?;
        ensure!(root.is_dir(), "{raw} is not a directory");
        Ok(Self { provenance: durable(&root), root, _clone: None })
    }

    fn clone(url: &str) -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("clone");
        let url = github_url(url);
        let status = Command::new("git")
            .args(["clone", "--depth", "1", "--quiet", "--"])
            .arg(&url)
            .arg(&root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .context("git is required to install a distribution from a URL")?;
        // A helper or URL rewrite can put credentials in Git's stderr even
        // when the original source is safe to persist.
        ensure!(status.success(), "Could not clone the distribution ({status}). Check the repository and Git authentication.");
        // A checkout's history is not distribution content.
        fs::remove_dir_all(root.join(".git")).context("Could not remove the checkout's .git directory")?;
        Ok(Self { root, provenance: url, _clone: Some(temp) })
    }
}

/// Whether a source names a git repository rather than a local directory.
pub fn is_git_source(raw: &str) -> bool {
    let raw = raw.trim();
    [".git", "git@", "ssh://", "git://", "http://", "https://", "file://"].iter().any(|prefix| raw.starts_with(prefix) || (prefix == &".git" && raw.ends_with(prefix)))
        || github_shorthand(raw)
}

/// `github.com/owner/repo` is a repository; one with no owner and no repo is not.
fn github_shorthand(raw: &str) -> bool {
    let Some(rest) = raw.strip_prefix("github.com/") else { return false };
    let mut segments = rest.trim_end_matches('/').split('/');
    match (segments.next(), segments.next(), segments.next()) {
        (Some(owner), Some(repo), None) => !owner.is_empty() && !repo.is_empty(),
        _ => false,
    }
}

/// A GitHub shorthand clones over HTTPS; every other source is handed to git as written.
fn github_url(raw: &str) -> String {
    if raw.starts_with("github.com/") {
        return format!("https://{}", raw.trim_end_matches('/'));
    }
    raw.trim().to_owned()
}

/// The profile-relative segments of a declared root, refusing anything that leaves the profile.
/// Split a managed path into its parts after checking the spelling every host would read: on Unix
/// `C:\outside` is one ordinary name and on Windows `\outside` is rooted, so a path that leaves the
/// profile on one host may not be accepted on the other.
fn parts_of(root: &str) -> Result<Vec<String>> {
    ensure!(!root.is_empty(), "A distribution-owned path is required");
    let drive = root.as_bytes().get(1) == Some(&b':');
    ensure!(
        !root.starts_with('/') && !root.starts_with('\\') && !drive,
        "A distribution-owned path cannot leave the profile: {root}"
    );
    let mut parts = Vec::new();
    for part in root.split(['/', '\\']) {
        if part.is_empty() {
            continue;
        }
        ensure!(part != "." && part != "..", "A distribution-owned path cannot leave the profile: {root}");
        parts.push(part.to_owned());
    }
    ensure!(!parts.is_empty(), "A distribution-owned path is required");
    Ok(parts)
}

/// One write the payload will make.
#[derive(Clone)]
enum Step {
    /// A shipped file.
    File { src: PathBuf, rel: Vec<String> },
    /// A skill folder published as a unit after reconciling local edits.
    Tree { src: PathBuf, rel: Vec<String> },
}

impl Step {
    fn rel(&self) -> &[String] {
        match self {
            Self::File { rel, .. } | Self::Tree { rel, .. } => rel,
        }
    }

    fn is_tree(&self) -> bool {
        matches!(self, Self::Tree { .. })
    }
}

/// Read the owned roots of a distribution and describe every write it would make, before anything
/// in the profile is touched.
fn plan(source: &Path, roots: &[String], report: &mut Report) -> Result<Vec<Step>> {
    let mut steps = Vec::new();
    for root in roots {
        let declared = parts_of(root)?;
        // A manifest may declare `CONFIG.YAML` where the disk holds `config.yaml`; every decision
        // below reads the shipped spelling, so the ownership rules and the write agree on one name.
        let Some(rel) = on_disk(source, &declared)? else { continue };
        if ownership(&rel) == Ownership::Preserved {
            report.excluded.push(rel.join("/"));
            continue;
        }
        // The manifest is not payload: the installer writes its own, carrying the resolved name,
        // the source and the install time.
        if rel.len() == 1 && rel[0] == MANIFEST_FILE {
            continue;
        }
        let path = joined(source, &rel);
        let metadata = fs::symlink_metadata(&path).with_context(|| format!("Could not read {}", path.display()))?;
        ensure!(!is_link_path(&path)?, "A profile distribution cannot contain links: {}", rel.join("/"));
        if metadata.is_dir() {
            walk(&path, &rel, report, &mut steps)?;
        } else {
            steps.push(Step::File { src: path, rel });
        }
    }
    let steps = dedupe(steps);
    one_cron_store(&steps)?;
    Ok(steps)
}

/// One shipped store, or none. `cron/JOBS.JSON` and `cron/jobs.json` are two source entries and one
/// profile file, so the second would be copied over the merged store: refuse both rather than pick
/// one.
fn one_cron_store(steps: &[Step]) -> Result<()> {
    let stores: Vec<String> = steps.iter().filter(|step| is_cron_store(step.rel())).map(|step| step.rel().join("/")).collect();
    ensure!(
        stores.len() <= 1,
        "The distribution ships more than one cron store; keep one: {}",
        stores.join(", ")
    );
    Ok(())
}

/// One step per destination. A manifest may name a folder and a file inside it - `cron` beside
/// `cron/jobs.json` is how an author says "these two, nothing else" - and the folder's own walk
/// already plans that file, so the second copy would be written after the merge and undo it. The
/// first mention of a destination wins, and a folder step owns everything below it.
fn dedupe(steps: Vec<Step>) -> Vec<Step> {
    let mut kept: Vec<Step> = Vec::with_capacity(steps.len());
    for step in steps {
        let rel = step.rel();
        if kept.iter().any(|existing| existing.rel() == rel || (existing.is_tree() && rel.starts_with(existing.rel()))) {
            continue;
        }
        if step.is_tree() {
            kept.retain(|existing| !existing.rel().starts_with(rel));
        }
        kept.push(step);
    }
    kept
}

/// The path as the distribution spells it. An exact segment wins; otherwise the single shipped
/// entry that differs only in case stands for it, so a manifest written for a case-insensitive
/// filesystem means the same file everywhere. Two shipped names for one declared path is refused,
/// and a declared root the distribution does not ship is skipped.
fn on_disk(source: &Path, rel: &[String]) -> Result<Option<Vec<String>>> {
    let mut spelling = Vec::with_capacity(rel.len());
    let mut dir = source.to_owned();
    for part in rel {
        // The leaf check below cannot catch a linked parent, so every selected directory is checked
        // before it is descended.
        ensure!(!is_link_path(&dir)?, "A profile distribution cannot contain links: {}", spelling.join("/"));
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => {
                let mut entries = entries.collect::<std::io::Result<Vec<_>>>().with_context(|| format!("Could not read {}", dir.display()))?;
                entries.sort_by_key(fs::DirEntry::file_name);
                entries
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error).with_context(|| format!("Could not read {}", dir.display())),
        };
        let mut folded = Vec::new();
        let mut exact = None;
        for entry in &entries {
            let name = entry.file_name().to_string_lossy().into_owned();
            if &name == part {
                exact = Some(name);
                break;
            }
            if name.to_lowercase() == part.to_lowercase() {
                folded.push(name);
            }
        }
        let name = match exact {
            Some(name) => name,
            None if folded.len() == 1 => folded.remove(0),
            None if folded.is_empty() => return Ok(None),
            // `entries` is sorted by file name, so the names are listed in one order on every host.
            None => bail!(
                "The distribution ships more than one name for {}: {}; distribution.yaml must name one",
                part,
                folded.join(", ")
            ),
        };
        dir.push(&name);
        spelling.push(name);
    }
    ensure!(!spelling.is_empty(), "distribution.yaml names the distribution root as one of its owned paths");
    Ok(Some(spelling))
}

/// Walk one shipped directory, collecting its files and skill folders.
fn walk(dir: &Path, rel: &[String], report: &mut Report, steps: &mut Vec<Step>) -> Result<()> {
    if rel.first().is_some_and(|root| names(root, SKILLS_ROOT)) && dir.join(SKILL_FILE).is_file() {
        // The folder is copied as a whole, so `walk` never reaches its children: scan them here,
        // before anything is written, or a shipped link reads the host into the profile.
        scan_links(dir, rel)?;
        steps.push(Step::Tree { src: dir.to_owned(), rel: rel.to_vec() });
        return Ok(());
    }
    for entry in sorted(dir)? {
        let mut child = rel.to_vec();
        child.push(entry.file_name().to_string_lossy().into_owned());
        // `file_type().is_symlink()` only knows the symlink and mount-point reparse tags on Windows;
        // any other reparse point reads as an ordinary file or folder, so the reparse bit decides
        // before the metadata is asked whether this entry is a folder to descend into.
        ensure!(!is_link(&entry)?, "A profile distribution cannot contain links: {}", child.join("/"));
        let metadata = entry.metadata().with_context(|| format!("Could not read {}", entry.path().display()))?;
        if ownership(&child) == Ownership::Preserved {
            report.excluded.push(child.join("/"));
            continue;
        }
        if metadata.is_dir() {
            walk(&entry.path(), &child, report, steps)?;
        } else {
            steps.push(Step::File { src: entry.path(), rel: child });
        }
    }
    Ok(())
}

/// Whether a path is a link. `symlink_metadata` reads the entry itself rather than what it points
/// at, so it never follows one, and a missing path is not a link. A Windows reparse point is a link
/// too: a directory junction reports as a directory, and reading or writing through one reaches
/// outside the profile.
/// Windows marks a symlink, and a junction, with the reparse-point attribute; without it a junction
/// reads as an ordinary folder. Kept out of `cfg(windows)` so the attribute test runs everywhere.
#[cfg_attr(not(windows), allow(dead_code))]
fn is_reparse(attributes: u32) -> bool {
    const REPARSE_POINT: u32 = 0x400;
    attributes & REPARSE_POINT != 0
}

fn is_link_path(path: &Path) -> Result<bool> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).with_context(|| format!("Could not read {}", path.display())),
    };
    if metadata.file_type().is_symlink() {
        return Ok(true);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if is_reparse(metadata.file_attributes()) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn is_link(entry: &fs::DirEntry) -> Result<bool> {
    is_link_path(&entry.path())
}

/// Refuse a link anywhere below a shipped folder. The scan reads each entry's own type, so it
/// neither follows a link nor descends through one.
fn scan_links(dir: &Path, rel: &[String]) -> Result<()> {
    for entry in sorted(dir)? {
        let mut child = rel.to_vec();
        child.push(entry.file_name().to_string_lossy().into_owned());
        ensure!(!is_link(&entry)?, "A profile distribution cannot contain links: {}", child.join("/"));
        if entry.file_type()?.is_dir() {
            scan_links(&entry.path(), &child)?;
        }
    }
    Ok(())
}

fn sorted(dir: &Path) -> Result<Vec<fs::DirEntry>> {
    let mut entries = fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(fs::DirEntry::file_name);
    Ok(entries)
}

/// Refuse every write this profile cannot take before the first one lands: a link at a managed
/// site is the operator's own configuration, and a file never replaces a directory (or the other
/// way round), so a refused payload leaves the profile exactly as it was.
fn validate(home: &Path, steps: &[Step]) -> Result<()> {
    for step in steps {
        let rel = step.rel();
        let mut path = home.to_owned();
        for (index, part) in rel.iter().enumerate() {
            path.push(part);
            let last = index + 1 == rel.len();
            ensure!(!is_link_path(&path)?, "{} is a link in this profile; remove it before installing this distribution", rel.join("/"));
            if !last {
                ensure!(
                    !path.is_file(),
                    "{} is a file in this profile, and the distribution ships {} below it",
                    rel[..=index].join("/"),
                    rel.join("/")
                );
            } else if step.is_tree() {
                ensure!(!path.is_file(), "{} is a file in this profile and the distribution ships a directory", rel.join("/"));
            } else {
                ensure!(!path.is_dir(), "{} is a directory in this profile and the distribution ships a file", rel.join("/"));
            }
        }
    }
    Ok(())
}

/// Copy one distribution into a profile, reporting what landed where. The manifest is written by
/// the caller, last.
fn payload(source: &Path, home: &Path, manifest: &mut Manifest, preserve_config: bool) -> Result<Report> {
    let mut report = Report {
        name: manifest.name.clone(),
        version: manifest.version.clone(),
        source: manifest.source.clone(),
        ..Default::default()
    };
    let mut steps = destinations(plan(source, &manifest.owned_roots(), &mut report)?, home)?;
    // The environment example is written after the payload, so its destination is checked with the
    // rest: a link or a directory there would otherwise fail half way through the update.
    let example = vec![ENV_EXAMPLE_FILE.to_owned()];
    // Only a file already in place, or one the plan itself supplies, keeps the example out of the
    // plan: a directory or a link there is the operator's to clear, and it is refused below rather
    // than skipped.
    let supplied_example = steps.iter().any(|step| step.rel() == [ENV_EXAMPLE_FILE.to_owned()]);
    let generate_example =
        !manifest.env_requires.is_empty() && !supplied_example && !home.join(ENV_EXAMPLE_FILE).is_file();
    let mut checked = steps.clone();
    if generate_example {
        checked.push(Step::File { src: PathBuf::new(), rel: example.clone() });
    }
    validate(home, &checked)?;
    recover_skill(home, &steps)?;
    let prepared = prepare_skills(home, &steps, manifest, &mut report)?;
    steps.retain(|step| !names(&step.rel()[0], SKILLS_ROOT));
    // A root entry the installer owns is reported even when no authored root reaches it: the
    // distribution shipped a credential store or user data, and the operator should read that.
    for entry in sorted(source)? {
        let name = entry.file_name().to_string_lossy().into_owned();
        if ownership(&[name.clone()]) == Ownership::Preserved {
            report.excluded.push(name);
        }
    }
    // Validate the cron merge now, but keep it private until every review is valid.
    let jobs = if let Some(index) = steps.iter().position(|step| is_cron_store(step.rel())) {
        let Step::File { src, .. } = steps.remove(index) else { unreachable!("the cron store is a file") };
        let (ids, file) = merge_jobs(&src, home)?;
        report.jobs = ids;
        Some(file)
    } else { None };
    propose_updates(home, &prepared, manifest, &mut report)?;
    for skill in prepared { skill.publish(home)?; }
    if let Some(jobs) = jobs {
        jobs.persist(home.join(CRON_ROOT).join(CRON_STORE)).context("Could not write the merged cron/jobs.json")?;
    }
    for step in &steps {
        write(home, step, preserve_config, &mut report)?;
    }
    if generate_example {
        fs::write(home.join(ENV_EXAMPLE_FILE), env_template(&manifest.env_requires)).context("Could not write .env.EXAMPLE")?;
        report.env_example = true;
    }
    report.review.sort();
    report.written.sort();
    report.kept.sort();
    report.excluded.sort();
    report.excluded.dedup();
    report.jobs.sort();
    Ok(report)
}

fn write(home: &Path, step: &Step, preserve_config: bool, report: &mut Report) -> Result<()> {
    match step {
        Step::Tree { .. } => {} // Already published from staging.
        Step::File { src, rel } => {
            let dest = joined(home, rel);
            let kept_config = preserve_config && dest.exists() && ownership(rel) == Ownership::Overridden;
            if kept_config {
                report.kept.push(rel.join("/"));
                return Ok(());
            }
            fs::create_dir_all(dest.parent().context("A profile path has no parent")?)?;
            fs::copy(src, &dest).with_context(|| format!("Could not write {}", dest.display()))?;
            report.written.push(rel.join("/"));
        }
    }
    Ok(())
}

// Prepared under the profile root, outside skill discovery. The live tree stays complete
// until every file, including local additions, has been read successfully.
struct PreparedSkill {
    stage: tempfile::TempDir,
    dest: PathBuf,
    key: String,
    edit: Option<Operation>,
    before: Option<LocalTree>,
}

const SWAP: &str = ".mercury-skill-swap";

type LocalTree = std::collections::BTreeMap<PathBuf, String>;

fn local_tree(root: &Path, key: &str) -> Result<LocalTree> {
    if root.is_file() {
        return Ok(LocalTree::from([(PathBuf::new(), fingerprint(root)?)]));
    }
    let mut files = LocalTree::new();
    let mut pending = vec![PathBuf::new()];
    while let Some(relative) = pending.pop() {
        let directory = root.join(&relative);
        ensure!(!is_link_path(&directory)?, "Cannot update a linked skill directory");
        for entry in sorted(&directory)? {
            let path = relative.join(entry.file_name());
            ensure!(!is_link(&entry)?, "{key}/{} is a link in this profile; move it before updating", path.to_string_lossy().replace('\\', "/"));
            if entry.file_type()?.is_dir() {
                files.insert(path.clone(), String::new());
                pending.push(path);
            } else {
                files.insert(path, fingerprint(&entry.path())?);
            }
        }
    }
    Ok(files)
}

impl PreparedSkill {
    fn publish(self, home: &Path) -> Result<()> {
        let fresh = self.stage.path().join("tree");
        fs::create_dir_all(self.dest.parent().context("A skill needs a parent")?)?;
        let Some(before) = self.before else {
            ensure!(!self.dest.try_exists()?, "Skill appeared while preparing the update. Retry");
            return Ok(publish_entry(&fresh, &self.dest)?);
        };
        // Reserve the backup exclusively. Never reuse somebody else's destination.
        let retired = tempfile::Builder::new().prefix(SWAP).rand_bytes(0).tempdir_in(home)?;
        fs::write(retired.path().join("target"), self.key)?;
        let old = retired.path().join("tree");
        fs::rename(&self.dest, &old).with_context(|| format!("Could not replace {}", self.dest.display()))?;
        swap_in(&fresh, &self.dest, &old, retired, &before)
    }
}

// A crash between the two renames leaves the original here. Only recover a known
// destination from the validated plan. A concurrent destination is never overwritten.
fn recover_skill(home: &Path, steps: &[Step]) -> Result<()> {
    let slot = home.join(SWAP);
    ensure!(!is_link_path(&slot)?, "Skill backup path is a link");
    if !slot.try_exists()? { return Ok(()); }
    let marker = slot.join("target");
    let old = slot.join("tree");
    ensure!(!is_link_path(&marker)? && !is_link_path(&old)?, "Invalid skill backup");
    let key = fs::read_to_string(marker).context("Skill backup path is occupied")?;
    let step = steps.iter().find(|s| names(&s.rel()[0], SKILLS_ROOT) && s.rel().join("/") == key)
        .context("Skill backup does not match the distribution. Review the backup before updating")?;
    let dest = joined(home, step.rel());
    if !dest.try_exists()? {
        ensure!(if step.is_tree() { old.is_dir() } else { old.is_file() }, "Incomplete skill backup");
        if step.is_tree() { scan_links(&old, step.rel())?; }
        restore_entry(&old, &dest, &slot)?;
    } else if !step.is_tree() && old.is_file() {
        // An interrupted older rollback may already have linked the two names.
        // Detach the backup without touching the live destination.
        let copy = tempfile::NamedTempFile::new_in(&slot)?;
        fs::copy(&old, copy.path())?;
        copy.persist(&old)?;
    }
    // Preserve the previous revision after an interrupted publication for operator review.
    let recovered = tempfile::Builder::new().prefix(".recovered-skill-").tempdir_in(home)?;
    fs::rename(slot, recovered.path().join("backup"))?;
    let _ = recovered.keep();
    Ok(())
}

type Fingerprints = std::collections::BTreeMap<String, String>;

fn prepare_skills(home: &Path, steps: &[Step], manifest: &mut Manifest, report: &mut Report) -> Result<Vec<PreparedSkill>> {
    let mut prepared = Vec::new();
    let previous = std::mem::take(&mut manifest.skill_files);
    for step in steps {
        let rel = step.rel();
        if !names(&rel[0], SKILLS_ROOT) { continue; }
        let key = rel.join("/");
        let dest = joined(home, rel);
        let stage = tempfile::Builder::new().prefix(".prepare-skill-").tempdir_in(home)?;
        let fresh = stage.path().join("tree");
        let before = dest.try_exists()?.then(|| local_tree(&dest, &key)).transpose()?;
        let src = match step {
            Step::File { src, .. } => {
                fs::copy(src, &fresh)?;
                // A regular-file swap needs atomic create-if-absent for both publication
                // and rollback. Refuse unsupported volumes while the old file is live.
                fs::hard_link(&fresh, stage.path().join("probe")).context("Skill reference updates need hard-link support")?;
                manifest.skill_files.insert(key.clone(), fingerprint(&fresh)?);
                let mut carry = Carry { previous: &previous, incoming: &mut manifest.skill_files, report };
                if before.is_some() && carry.keep_local(&dest, &key)? {
                    carry.report.kept.push(key);
                } else {
                    carry.report.written.push(key.clone());
                    prepared.push(PreparedSkill { stage, dest, key, edit: None, before });
                }
                continue;
            }
            Step::Tree { src, .. } => src,
        };
        fs::create_dir(&fresh)?;
        let start = report.written.len();
        copy_tree(src, &fresh, rel, report)?;
        for file in &report.written[start..] {
            let staged = fresh.join(&file[key.len()+1..]);
            manifest.skill_files.insert(file.clone(), fingerprint(&staged)?);
        }
        let edit = managed_update(home, &key, &fresh, &previous, manifest, report)?;
        if before.is_some() {
            let mut carry = Carry { previous: &previous, incoming: &mut manifest.skill_files, report };
            carry.collect(&dest, &fresh, rel)?;
        }
        prepared.push(PreparedSkill { stage, dest, key, edit, before });
    }
    Ok(prepared)
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedSkill {
    accepted: Fingerprints,
    offered: Fingerprints,
    pending: Option<String>,
}

// Only a previously imported, matching guide identifies a managed copy. A plugin
// document, a protected skill or a name alone never grants distribution ownership.
fn managed_update(home: &Path, key: &str, fresh: &Path, previous: &Fingerprints, manifest: &mut Manifest, report: &mut Report) -> Result<Option<Operation>> {
    let guide = format!("{key}/{SKILL_FILE}");
    if !previous.contains_key(&guide) { return Ok(None); }
    let name = key.rsplit('/').next().unwrap_or(key);
    let store = Store::new(home);
    if !store.list(false)?.iter().any(|s| s.name == name && s.origin == "profile_import" && !s.protected) {
        return Ok(None);
    }
    let current = store.read_snapshot(name)?;
    let prefix = format!("{key}/");
    let subset = |files: &Fingerprints| files.iter().filter(|(k, _)| k.starts_with(&prefix))
        .map(|(k, v)| (k.clone(), v.clone())).collect();
    let state = manifest.imported_skills.entry(key.to_owned())
        .or_insert_with(|| ImportedSkill { accepted: subset(previous), ..Default::default() });
    if let Some(id) = &state.pending && store.reviews()?.iter().any(|r| &r.id == id) {
        if !report.managed_reviews.contains(id) { report.managed_reviews.push(id.clone()); }
        return Ok(None);
    }
    // Settled reviews are pruned. The active revision, including an approval that
    // raced the last manifest write, tells us whether the offered changes landed.
    state.pending = None;
    let offered = subset(&manifest.skill_files);
    let live: Fingerprints = current.files.iter().map(|(path, text)| (format!("{prefix}{path}"), sha256(text.as_bytes()))).collect();
    state.reconcile(&guide, &live, &offered);
    if live.get(&guide) != state.accepted.get(&guide) { return Ok(None); }
    if offered == state.offered { return Ok(None); }
    state.offered = offered;
    let incoming = &state.offered;
    let previous = &state.accepted;
    let mut files = vec![];
    for (path, digest) in incoming {
        let Some(relative) = path.strip_prefix(&prefix) else { continue };
        if previous.get(path) == Some(digest) { continue; }
        let content = fs::read_to_string(fresh.join(relative))?;
        if current.files.get(relative) != Some(&content) {
            files.push(FileEdit::Put { path: relative.into(), content });
        }
    }
    for path in current.files.keys() {
        let full = format!("{prefix}{path}");
        if previous.contains_key(&full) && !incoming.contains_key(&full) {
            files.push(FileEdit::Remove { path: path.clone() });
        }
    }
    Ok((!files.is_empty()).then(|| Operation {
        name: name.to_owned(), action: SkillAction::Edit,
        expected_revision: Some(current.skill.revision), files,
    }))
}

impl ImportedSkill {
    fn reconcile(&mut self, guide: &str, live: &Fingerprints, incoming: &Fingerprints) {
        let Some(hash) = live.get(guide) else { return };
        if self.offered.get(guide) == Some(hash)
            && (self.accepted.get(guide) != Some(hash) || applied(live, &self.accepted, &self.offered)) {
            self.accepted = self.offered.clone();
        }
        if incoming.get(guide) == Some(hash) {
            if applied(live, &self.accepted, incoming) {
                self.accepted = incoming.clone();
            } else {
                // A manually reconciled guide does not settle unseen reference changes.
                self.accepted.insert(guide.into(), hash.clone());
            }
        }
    }
}

fn applied(live: &Fingerprints, accepted: &Fingerprints, candidate: &Fingerprints) -> bool {
    accepted.keys().chain(candidate.keys()).all(|path| {
        accepted.get(path) == candidate.get(path) || live.get(path) == candidate.get(path)
    })
}

fn propose_updates(home: &Path, prepared: &[PreparedSkill], manifest: &mut Manifest, report: &mut Report) -> Result<()> {
    let edits: Vec<_> = prepared.iter().filter_map(|s| s.edit.clone()).collect();
    if edits.is_empty() { return Ok(()); }
    let fingerprint = sha256(&serde_json::to_vec(&edits)?);
    let request = sha256(format!("distribution-skill\0{}\0{fingerprint}", report.source).as_bytes());
    let source = ProposalSource { origin: ProposalOrigin::ProfileImport, session_id: None };
    let review = Store::new(home).propose_command_from(&request, &fingerprint, edits, source)?;
    if review.status == mercury_engine::managed_skills::ReviewStatus::Pending {
        for skill in prepared.iter().filter(|s| s.edit.is_some()) {
            manifest.imported_skills.get_mut(&skill.key).context("Missing import baseline")?.pending = Some(review.id.clone());
        }
        report.managed_reviews.push(review.id);
    }
    Ok(())
}

fn fingerprint(path: &Path) -> Result<String> {
    ensure!(fs::symlink_metadata(path)?.is_file() && !is_link_path(path)?, "Expected a regular skill file");
    Ok(sha256(&fs::read(path).with_context(|| format!("Could not read {}", path.display()))?))
}

struct Carry<'a> {
    previous: &'a Fingerprints,
    incoming: &'a mut Fingerprints,
    report: &'a mut Report,
}

impl Carry<'_> {
    fn collect(&mut self, existing: &Path, fresh: &Path, rel: &[String]) -> Result<()> {
        for entry in sorted(existing)? {
            let mut child = rel.to_vec();
            child.push(entry.file_name().into_string().map_err(|_| anyhow::anyhow!("Non-UTF8 skill filename"))?);
            let key = child.join("/");
            let path = entry.path();
            let ship = fresh.join(entry.file_name());
            ensure!(!is_link(&entry)?, "{key} is a link in this profile; move it before updating");
            if ownership(&child) == Ownership::Preserved {
                self.keep(&path, &ship, key)?;
            } else if entry.file_type()?.is_dir() {
                if path.join(SKILL_FILE).is_file() && !ship.join(SKILL_FILE).is_file() {
                    ensure!(!ship.try_exists()?, "{key} is a skill this profile installed, and the distribution ships files there; move one before updating");
                    self.keep(&path, &ship, key)?;
                } else {
                    ensure!(!ship.is_file(), "Review the skill file and directory collision at {key}");
                    self.collect(&path, &ship, &child)?;
                }
            } else {
                self.file(&path, &ship, key)?;
            }
        }
        Ok(())
    }

    fn file(&mut self, local: &Path, ship: &Path, key: String) -> Result<()> {
        ensure!(!ship.try_exists()? || self.incoming.contains_key(&key), "Review the skill path collision at {key}");
        if self.keep_local(local, &key)? {
            self.keep(local, ship, key)?;
        }
        Ok(())
    }

    fn keep_local(&mut self, local: &Path, key: &str) -> Result<bool> {
        let old = self.previous.get(key);
        let incoming = self.incoming.get(key);
        let current = fingerprint(local)?;
        if old == Some(&current) || incoming == Some(&current) {
            return Ok(false);
        }
        if old != incoming {
            // Keep the last common revision until the operator reconciles the two copies.
            self.report.review.push(key.to_owned());
            match old {
                Some(hash) => { self.incoming.insert(key.to_owned(), hash.clone()); }
                None => { self.incoming.remove(key); }
            }
        }
        Ok(true)
    }

    fn keep(&mut self, path: &Path, ship: &Path, key: String) -> Result<()> {
        copy_entry(path, ship)?;
        self.report.written.retain(|written| written != &key);
        self.report.kept.push(key);
        Ok(())
    }
}

// All entries are on the same filesystem. Linking a staged regular file is an
// atomic create-if-absent. The temporary folder owns the extra link until cleanup.
fn publish_entry(from: &Path, dest: &Path) -> std::io::Result<()> {
    if fs::symlink_metadata(from)?.is_file() {
        fs::hard_link(from, dest)
    } else {
        fs::rename(from, dest)
    }
}

// A crash after restoring a regular file must leave an independent backup.
fn restore_entry(old: &Path, dest: &Path, slot: &Path) -> Result<()> {
    if fs::symlink_metadata(old)?.is_file() {
        let copy = tempfile::NamedTempFile::new_in(slot)?;
        fs::copy(old, copy.path())?;
        copy.persist_noclobber(dest)?;
    } else {
        fs::rename(old, dest)?;
    }
    Ok(())
}

/// Put the freshly built folder where the retired one was, then let the retired folder go. A writer
/// that recreates `dest` in between makes both renames fail; the retired folder is then the only
/// copy of the profile's tree, so it is kept on disk (`TempDir::keep`) and named in the error with
/// both failures, and whatever the other writer put at `dest` is left alone.
fn swap_in(fresh: &Path, dest: &Path, old: &Path, retired: tempfile::TempDir, before: &LocalTree) -> Result<()> {
    let publish = || -> Result<()> {
        ensure!(&local_tree(old, "retired")? == before, "Skill changed while preparing the update. Retry");
        publish_entry(fresh, dest)?;
        Ok(())
    };
    if let Err(error) = publish() {
        return match restore_entry(old, dest, retired.path()) {
            Ok(()) => Err(error).with_context(|| format!("Could not write {}", dest.display())),
            Err(restore) => {
                let kept = retired.keep();
                Err(error).with_context(|| {
                    format!(
                        "Could not write {} and the folder it replaces could not be moved back ({}); it is kept at {} - recover its contents from there",
                        dest.display(),
                        restore,
                        kept.display()
                    )
                })
            }
        };
    }
    Ok(())
}

/// Copy one preserved entry, a file or a whole folder, into the folder replacing its old home.
fn copy_entry(from: &Path, to: &Path) -> Result<()> {
    ensure!(!is_link_path(from)?, "{} is a link in this profile; move it before updating", from.display());
    if from.is_dir() {
        fs::create_dir_all(to)?;
        for entry in sorted(from)? {
            copy_entry(&entry.path(), &to.join(entry.file_name()))?;
        }
        return Ok(());
    }
    fs::create_dir_all(to.parent().context("A profile path has no parent")?)?;
    fs::copy(from, to).with_context(|| format!("Could not write {}", to.display()))?;
    Ok(())
}

/// Copy a skill folder's contents, leaving the installer's credential stores at any depth alone.
fn copy_tree(src: &Path, dest: &Path, rel: &[String], report: &mut Report) -> Result<()> {
    for entry in sorted(src)? {
        let mut child = rel.to_vec();
        child.push(entry.file_name().into_string().map_err(|_| anyhow::anyhow!("Non-UTF8 skill filename"))?);
        if ownership(&child) == Ownership::Preserved {
            report.excluded.push(child.join("/"));
            continue;
        }
        let path = dest.join(entry.file_name());
        // `walk` refuses a link below a shipped folder before the first write, and the check is
        // repeated here because the source can change between the plan and the copy.
        ensure!(!is_link(&entry)?, "A profile distribution cannot contain links: {}", child.join("/"));
        if entry.file_type()?.is_dir() {
            fs::create_dir_all(&path)?;
            copy_tree(&entry.path(), &path, &child, report)?;
        } else {
            fs::copy(entry.path(), &path).with_context(|| format!("Could not write {}", path.display()))?;
            report.written.push(child.join("/"));
        }
    }
    Ok(())
}

/// The destination every step writes: the shipped template lands as the example, and a reserved
/// name under the spelling the profile already holds. Both are decided before [`validate`] runs, so
/// the path that is checked is the path that is written.
fn destinations(steps: Vec<Step>, home: &Path) -> Result<Vec<Step>> {
    let mut planned = Vec::with_capacity(steps.len());
    for step in steps {
        let mut rel = step.rel().to_vec();
        if rel.len() == 1 {
            if names(&rel[0], ENV_TEMPLATE_FILE) {
                rel[0] = ENV_EXAMPLE_FILE.to_owned();
            }
            if ownership(&rel) == Ownership::Overridden {
                if let Some(held) = held_name(home, &rel[0])? {
                    rel[0] = held;
                }
            }
        }
        // The merge writes this one path, so the check has to read it: a ship that spells the
        // parent `CRON` still lands in `cron/jobs.json`.
        if is_cron_store(&rel) {
            rel = vec![CRON_ROOT.to_owned(), CRON_STORE.to_owned()];
        }
        if rel == step.rel() {
            planned.push(step);
            continue;
        }
        planned.push(match step {
            Step::File { src, .. } => Step::File { src, rel },
            Step::Tree { src, .. } => Step::Tree { src, rel },
        });
    }
    Ok(planned)
}

/// The spelling this profile already holds for a root-level entry, if it holds one. A protected
/// name is one file: on a case-insensitive filesystem both spellings are the same entry, and on a
/// case-sensitive one writing the ship's spelling beside the held one would leave two of them.
fn held_name(dir: &Path, name: &str) -> Result<Option<String>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("Could not read {}", dir.display())),
    };
    let mut folded = Vec::new();
    for entry in entries {
        let entry = entry.with_context(|| format!("Could not read {}", dir.display()))?;
        let held = entry.file_name().to_string_lossy().into_owned();
        if held == name {
            return Ok(Some(held));
        }
        if held.eq_ignore_ascii_case(name) {
            folded.push(held);
        }
    }
    Ok(if folded.len() == 1 { folded.pop() } else { None })
}

/// Whether a step is the profile's cron store: the one file the merge owns.
fn is_cron_store(rel: &[String]) -> bool {
    rel.len() == 2 && names(&rel[0], CRON_ROOT) && names(&rel[1], CRON_STORE)
}

/// One shipped cron store, and the profile's own beside it.
#[derive(Debug, Default, Deserialize, Serialize)]
struct JobStore {
    #[serde(default)]
    jobs: Vec<Job>,
    // Until the scheduler migrates this file, runs, Inbox and other records live beside jobs.
    // Only the local document is written back. Never import the author's history.
    #[serde(flatten)]
    records: std::collections::BTreeMap<String, serde_json::Value>,
}

/// Merge a distribution's cron definitions by job id. Shipped definitions refresh in place and
/// every job keeps the installer's own run state; a newly shipped job arrives paused, so nothing
/// starts running behind the operator's back.
fn merge_jobs(shipped: &Path, home: &Path) -> Result<(Vec<String>, tempfile::NamedTempFile)> {
    let shipped_bytes = fs::read(shipped).with_context(|| format!("Could not read {}", shipped.display()))?;
    let shipped: JobStore = serde_json::from_slice(&shipped_bytes).context("The distribution's cron/jobs.json is not valid JSON")?;
    let store = home.join(CRON_ROOT).join(CRON_STORE);
    let mut local: JobStore = match fs::read(&store) {
        Ok(bytes) => serde_json::from_slice(&bytes).context("This profile's cron/jobs.json is not valid JSON; fix or remove it and retry")?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => JobStore::default(),
        Err(error) => return Err(error).with_context(|| format!("Could not read {}", store.display())),
    };
    let mut ids = Vec::new();
    for mut job in shipped.jobs {
        let id = job.id.trim().to_owned();
        ensure!(!id.is_empty(), "The distribution's cron/jobs.json ships a job with no id");
        // The trimmed id is what is stored and what is matched: a shipped " sync " is the same job
        // as "sync" on the next update, not a new paused duplicate beside it.
        job.id = id.clone();
        match local.jobs.iter_mut().find(|existing| existing.id.trim() == id) {
            Some(existing) => {
                job.enabled = existing.enabled;
                job.state = existing.state.clone();
                job.paused_at = existing.paused_at.clone();
                job.next_run_at = existing.next_run_at.clone();
                job.last_run_at = existing.last_run_at.clone();
                job.last_status = existing.last_status.clone();
                job.last_error = existing.last_error.clone();
                job.created_at = existing.created_at.clone();
                *existing = job;
            }
            None => {
                job.enabled = false;
                job.state = "paused".to_owned();
                job.paused_at = Some(stamp());
                job.next_run_at = None;
                local.jobs.push(job);
            }
        }
        ids.push(id);
    }
    fs::create_dir_all(home.join(CRON_ROOT))?;
    let body = serde_json::to_vec_pretty(&local)?;
    use std::io::Write as _;
    let mut file = tempfile::NamedTempFile::new_in(home.join(CRON_ROOT))?;
    file.write_all(&body)?;
    Ok((ids, file))
}

/// The `.env.EXAMPLE` body for a manifest that lists its environment.
fn env_template(requires: &[EnvRequirement]) -> String {
    let mut lines = vec![
        "# Environment variables required by this distribution.".to_owned(),
        "# Copy to `.env` and fill in your own values before running.".to_owned(),
        String::new(),
    ];
    for requirement in requires {
        if !requirement.description.is_empty() {
            lines.push(format!("# {}", requirement.description));
        }
        let value = requirement.default.as_deref().unwrap_or_default();
        if requirement.required {
            lines.push("# (required)".to_owned());
            lines.push(format!("{}={value}", requirement.name));
        } else {
            lines.push("# (optional)".to_owned());
            lines.push(format!("# {}={value}", requirement.name));
        }
        lines.push(String::new());
    }
    let mut body = lines.join("\n");
    body.truncate(body.trim_end_matches('\n').len());
    body.push('\n');
    body
}

fn joined(base: &Path, parts: &[String]) -> PathBuf {
    parts.iter().fold(base.to_owned(), |path, part| path.join(part))
}

/// The install/update record's timestamp: one second's precision, always UTC.
fn stamp() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

impl Library {
    /// Install a distribution into a new profile. `name` overrides the manifest's name, so two
    /// operators can run the same distribution side by side.
    pub fn install_distribution(&self, source: &str, name: Option<&str>) -> Result<Report> {
        let staged = Staged::resolve(source)?;
        let mut manifest = Manifest::read(&staged.root)?.with_context(|| format!("{source} ships no {MANIFEST_FILE}, so it is not a profile distribution"))?;
        let name = name.map(str::trim).filter(|name| !name.is_empty()).unwrap_or(&manifest.name);
        ensure!(
            crate::profiles::valid_name(name),
            "Invalid profile name: use lowercase letters, digits, hyphens and underscores, starting with a letter or digit, and not \"default\""
        );
        let _lock = self.lock_profiles()?;
        let target = self.profile_path(name)?;
        ensure!(!target.exists(), "A profile named {name} already exists; update it instead of installing over it");
        let profiles = self.ensure_profiles_dir()?;
        // The profile is finished in staging and published with one move, so a payload that fails
        // to apply leaves no half-made profile behind and the same source can be tried again.
        let staging = tempfile::Builder::new().prefix(".install-").tempdir_in(&profiles)?;
        let home = staging.path().join(name);
        fs::create_dir(&home)?;
        mercury_engine::profile_home::write_identity(&home)?;
        manifest.name = name.to_owned();
        manifest.source = staged.provenance.clone();
        manifest.installed_at = stamp();
        manifest.skill_files.clear();
        manifest.imported_skills.clear();
        let report = payload(&staged.root, &home, &mut manifest, false)?;
        manifest.write(&home)?;
        fs::rename(&home, &target).context("Could not add the installed profile")?;
        Ok(report)
    }

    /// Refresh an installed distribution from its recorded source: distribution-owned files are
    /// replaced, the operator's data is never touched, and `config.yaml` is kept unless
    /// `force_config` asks for the author's copy.
    pub fn update_distribution(&self, name: &str, force_config: bool) -> Result<Report> {
        let _lock = self.lock_profiles()?;
        let home = self.profile_path(name)?;
        ensure!(home.is_dir(), "No such profile");
        let existing = Manifest::read(&home)?.with_context(|| format!("{name} is not a distribution: it has no {MANIFEST_FILE}"))?;
        ensure!(!existing.source.trim().is_empty(), "{name} records no source; install it again from its repository");
        let staged = Staged::resolve(&existing.source)?;
        let mut manifest = Manifest::read(&staged.root)?.with_context(|| format!("{} ships no {MANIFEST_FILE}", existing.source))?;
        manifest.name = name.to_owned();
        manifest.source = existing.source;
        manifest.installed_at = stamp();
        manifest.skill_files = existing.skill_files;
        manifest.imported_skills = existing.imported_skills;
        let report = payload(&staged.root, &home, &mut manifest, !force_config)?;
        manifest.write(&home)?;
        Ok(report)
    }

    /// The distribution a profile was installed from, when it has a manifest.
    pub fn distribution(&self, name: &str) -> Result<Option<Manifest>> {
        Manifest::read(&self.profile_path(name)?)
    }
}

#[cfg(test)]
#[path = "distribution/tests.rs"]
mod tests;
