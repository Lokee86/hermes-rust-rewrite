//! Native stock plugins linked into this installation.

use crate::owner;
use anyhow::{Context, Result, ensure};
use mercury_library::{Library, memory_plugin::MemoryPlugin};
use reliquary_governance::{PolicyCatalog, ProfileId, ScopeId, VerifiedIdentity};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Absent catalog entries are distinct from packages that fail verification.
/// Each adapter decides whether a package must be offered for its platform.
pub fn verified_platform_version(root: &Path, name: &str) -> Result<Option<String>> {
    use mercury_engine::plugins::{self, PluginSource, ProvenanceState};

    let catalog = plugins::updates::catalog_for_review(root)?;
    let mut rows = catalog.into_iter().filter(|row| row.name == name);
    let Some(row) = rows.next() else { return Ok(None) };
    ensure!(rows.next().is_none(), "Multiple {name} catalog entries");
    ensure!(row.category == "platform", "{name} is not a platform package");
    let source = PluginSource::from_catalog(&row.entry)?;
    let mut packages = plugins::installed(root)?.into_iter().filter(|p| p.name == name);
    let package = packages.next().with_context(|| format!("{name} catalog package is not installed in this profile"))?;
    ensure!(packages.next().is_none(), "Multiple {name} installations");
    ensure!(
        package.provenance.as_ref().map(|p| &p.source) == Some(&source)
            && plugins::provenance_status(root, &package).state == ProvenanceState::Trusted,
        "{name} catalog package is not trusted"
    );
    ensure!(package.enabled, "{name} catalog package is installed but disabled");
    Ok(Some(package.version))
}

/// An optional local messaging queue can commit its own state in the same
/// profile transaction as the gateway notification. Only the owner sends.
#[derive(Clone, Copy)]
pub struct MessagingPlugin {
    pub enabled: fn(&Path) -> bool,
    pub methods: &'static [&'static str],
    pub command: fn(&rusqlite::Transaction<'_>, &str, &serde_json::Value) -> Result<serde_json::Value>,
}

/// Cross-chat suggestions live in an optional store. The gateway chooses the
/// root and proves the caller owns it before any callback receives a prompt.
#[derive(Clone, Copy)]
pub struct PromptHistoryPlugin {
    pub consent: fn(&Path) -> Option<uuid::Uuid>,
    pub list: fn(&Path, uuid::Uuid) -> Result<Vec<String>>,
    pub add: fn(&Path, uuid::Uuid, &str) -> Result<bool>,
}

/// A stock plugin owns the queue and its state transitions. The gateway
/// alone creates sessions, selects routes, admits turns and reads receipts.
#[derive(Clone, Copy)]
pub struct WorkerPlugin {
    pub enabled: fn(&Path) -> bool,
    pub methods: &'static [&'static str],
    /// Return only existing bindings to reconcile before this command.
    pub pending: fn(&Path, &str, &str, &serde_json::Value) -> Result<Vec<(String, String)>>,
    pub command: fn(&Path, &str, &str, serde_json::Value) -> Result<WorkerAction>,
    /// Persist the session before its first submission. Only one caller may win.
    pub bind: fn(&Path, &str, &str) -> Result<bool>,
    pub record: fn(&Path, &str, WorkerReport) -> Result<serde_json::Value>,
}

pub enum WorkerAction {
    Reply(serde_json::Value),
    Dispatch(WorkerJob),
}

pub struct WorkerJob {
    pub key: String,
    pub title: String,
    pub prompt: String,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub session: Option<String>,
    pub cancel: bool,
}

pub enum WorkerReport {
    Receipt(serde_json::Value),
    Uncertain,
    Retryable,
    ModelUnavailable,
    /// The gateway refused the route before recording an admission.
    RejectedRoute,
}

type InitializeTeams =
    fn(&Path, &str, VerifiedIdentity, ProfileId, ScopeId) -> Result<PolicyCatalog>;

/// One rendered document page: the 1-based page number and the image file the
/// document plugin wrote under the gateway's staging directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedPage {
    pub page: u32,
    pub path: PathBuf,
}

/// A static failure message from the document plugin. Renderer output and
/// paths never reach error text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DocumentRenderError {
    pub message: &'static str,
}

/// The optional stock image-generation client is built in the gateway assembly from the
/// `mercury-image-plugin` crate; core carries the engine's tool-side type unchanged.
pub use mercury_engine::media_tools::{ImageOutput as ImagePluginOutput, ImagePlugin as ImageClient};

/// Rendering entry points supplied by the stock document plugin.
#[derive(Clone, Copy)]
pub struct DocumentPlugin {
    /// Whether a PDF page renderer is available, checked without running a process.
    pub available: fn() -> bool,
    /// Render pages `first_page..=last_page` of `pdf` as PNG files under `dir`.
    pub render:
        fn(&Path, &Path, u32, u32, Duration) -> Result<Vec<RenderedPage>, DocumentRenderError>,
}

/// Policy storage entry points supplied by the stock Teams plugin.
#[derive(Clone, Copy)]
pub struct TeamsPlugin {
    /// Open the policy at the profile's catalog path if it exists.
    pub load: fn(&Path) -> Result<Option<PolicyCatalog>>,
    /// Create the catalog at the supplied path with the owner's initial General scope.
    pub initialize: InitializeTeams,
}

#[cfg(test)]
pub(crate) const TEST_TEAMS: TeamsPlugin = TeamsPlugin {
    load: mercury_teams_plugin::load,
    initialize: mercury_teams_plugin::initialize,
};

pub fn has_memory_plugin() -> bool {
    memory_plugin().is_some()
}

pub(super) fn memory_plugin() -> Option<&'static dyn MemoryPlugin> {
    #[cfg(feature = "reliquary")]
    return Some(&mercury_reliquary_plugin::Reliquary);
    #[cfg(not(feature = "reliquary"))]
    None
}

pub fn delete_profile(library: &Library, name: &str) -> Result<()> {
    let home = match library.profile_path_for_deletion(name) {
        Ok(home) => home,
        Err(error) => {
            // The folder is already gone, so there is no owner to stop and nothing to purge: deleting
            // again only finishes the recorded deletion, clearing its record under the registry lock.
            // A missing profile with no unfinished deletion keeps the refusal it had.
            if library.profile_delete_incomplete(name) {
                return library.delete_profile_with_cleanup(name, |home| purge_profile_data(home, name));
            }
            return Err(error);
        }
    };
    let _profiles = owner::lock_profile_renames(&home)?;
    let _installation = mercury_engine::plugins::lock_profile_plugin_deletion(&home)?;
    let active_check = owner::try_local_owner_lock(&home)?
        .context("Stop this profile's gateway before deleting the profile")?;
    // Startup takes the parent fence, so the owner file can be closed before
    // recursively deleting the profile on Windows.
    drop(active_check);
    library.delete_profile_with_cleanup(name, |home| purge_profile_data(home, name))
}

pub(crate) fn delete_bot(library: &Library, name: &str) -> Result<mercury_library::BotDeletion> {
    library.delete_bot_with_cleanup(name, |home| purge_profile_data(home, name))
}

pub(crate) fn purge_profile_data(home: &std::path::Path, name: &str) -> Result<()> {
    if let Some(plugin) = memory_plugin() {
        return plugin.purge_profile_data(home, name);
    }
    match std::fs::symlink_metadata(home.join("plugin-data").join("reliquary-storage.json")) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
        Ok(_) => {
            anyhow::bail!("Delete this profile using a build that includes its Reliquary plugin")
        }
    }
}

pub fn rename_profile(library: &Library, from: &str, to: &str) -> Result<Option<String>> {
    ensure!(from != "default", "The default profile can't be renamed");
    let home = library.profile_path(from)?;
    let _renames = owner::lock_profile_renames(&home)?;
    let _installation = mercury_engine::plugins::lock_profile_plugin_deletion(&home)?;
    let active_check = owner::try_local_owner_lock(&home)?
        .context("Stop this profile's gateway before renaming the profile")?;
    drop(active_check);
    let Some(plugin) = memory_plugin() else {
        library.rename_profile(from, to)?;
        return Ok(None);
    };
    plugin.rename_profile(library, from, to)
}

#[cfg(all(test, not(feature = "reliquary")))]
mod tests {
    use super::*;

    #[test]
    fn profile_with_reliquary_registration_can_be_retried_in_a_build_with_the_plugin() {
        let temp = tempfile::tempdir().unwrap();
        let library = Library::open(temp.path()).unwrap();
        let profile = library.create_profile("work").unwrap();
        let ordinary = library.create_profile("ordinary").unwrap();
        let plugin_data = profile.path.join("plugin-data");
        std::fs::create_dir(&plugin_data).unwrap();
        std::fs::write(plugin_data.join("reliquary-storage.json"), b"{}").unwrap();

        assert!(delete_profile(&library, &profile.name).is_err());
        assert!(plugin_data.join("reliquary-storage.json").is_file());
        delete_profile(&library, &ordinary.name).unwrap();
        assert!(!ordinary.path.exists());
    }
}

#[cfg(test)]
mod delete_finish_tests {
    use super::*;

    #[test]
    fn deleting_a_profile_whose_folder_is_gone_finishes_its_recorded_deletion() {
        let temp = tempfile::tempdir().unwrap();
        let library = Library::open(temp.path()).unwrap();
        let profile = library.create_profile("work").unwrap();
        // A refused deletion leaves the profile recorded incomplete...
        assert!(library.delete_profile_with_cleanup("work", |_home| anyhow::bail!("refused")).is_err());
        assert!(library.profile_delete_incomplete("work"));
        // ...and the removal then lands without the record being finished (a stop in between).
        std::fs::remove_dir_all(&profile.path).unwrap();
        // Deleting again through the gateway entry point finishes it instead of refusing "no such profile".
        delete_profile(&library, "work").unwrap();
        assert!(!library.profile_delete_incomplete("work"), "the finish clears the record");
        assert!(delete_profile(&library, "ghost").is_err(), "a missing profile with no unfinished deletion still refuses");
    }
}
