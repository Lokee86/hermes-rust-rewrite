//! The registry's view of a profile's effective settings.
//!
//! Precedence belongs to the registry: a local administrator pin in `managed/config.json` wins
//! over the remote layer the optional management plugin installs in `managed/remote.json`, which
//! wins over the profile's own `agent-settings.json` and the typed defaults. The write surfaces
//! in `ProfileSettings` refuse a pinned setting, so the same answer serves both.
use crate::Library;
use anyhow::{Result, ensure};
use mercury_engine::settings::managed::{Effective, Report};

impl Library {
    /// The effective settings of `profile`: every leaf with the source that decides it, and the
    /// registry's redacted layer problems. A setting that looks secret-shaped is never printed
    /// by the layers' own reports, so the entries carry only settings a profile stores itself.
    pub fn effective_settings(&self, profile: &str) -> Result<Report> {
        let root = self.profile_path(profile)?;
        ensure!(root.is_dir(), "Profile {profile} does not exist");
        mercury_engine::settings::managed::report(&root)
    }

    /// One effective setting of `profile`, when it is named.
    pub fn effective_setting(&self, profile: &str, key: &str) -> Result<Option<Effective>> {
        Ok(self.effective_settings(profile)?.entries.into_iter().find(|entry| entry.key == key))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mercury_engine::settings::ProfileSettings;
    use std::fs;

    #[test]
    fn the_registry_reports_each_profiles_effective_setting_and_its_source() {
        let home = tempfile::tempdir().unwrap();
        let store = home.path().join("store");
        let registry = Library::open(&store).unwrap().registry().unwrap();
        registry.create_profile("alpha").unwrap();
        registry.create_profile("beta").unwrap();
        registry.create_profile("gamma").unwrap();
        let alpha = store.join("profiles/alpha");
        let beta = store.join("profiles/beta");
        ProfileSettings::update_dotted(&Library::open(&alpha).unwrap(), "approval_mode", serde_json::json!("off")).unwrap();
        ProfileSettings::update_dotted(&Library::open(&beta).unwrap(), "approval_mode", serde_json::json!("manual")).unwrap();
        fs::create_dir_all(alpha.join("managed")).unwrap();
        fs::write(alpha.join("managed/config.json"), r#"{"pins":{"approval_mode":"manual","redact_secrets":false}}"#).unwrap();

        let shown = registry.effective_setting("alpha", "approval_mode").unwrap().unwrap();
        assert_eq!((shown.value.clone(), shown.source.as_str()), (serde_json::json!("manual"), "managed/config.json"));
        let shown = registry.effective_setting("beta", "approval_mode").unwrap().unwrap();
        assert_eq!((shown.value.clone(), shown.source.as_str()), (serde_json::json!("manual"), "profile"));
        let gamma = registry.effective_setting("gamma", "redact_secrets").unwrap().unwrap();
        assert_eq!((gamma.value.clone(), gamma.source.as_str()), (serde_json::json!(true), "default"), "a profile with no stored file reports the default");
        assert_eq!(registry.effective_setting("beta", "redact_secrets").unwrap().unwrap().source, "profile");
        assert!(registry.effective_setting("alpha", "no_such_setting").unwrap().is_none());

        let report = registry.effective_settings("alpha").unwrap();
        assert!(report.problems.is_empty());
        assert!(report.entries.iter().all(|entry| entry.key != "settings_version"));
    }

    #[test]
    fn an_unknown_profile_has_no_effective_settings() {
        let home = tempfile::tempdir().unwrap();
        let registry = Library::open(home.path().join("store")).unwrap().registry().unwrap();
        let error = registry.effective_settings("absent").unwrap_err();
        assert!(format!("{error:#}").contains("Profile absent does not exist"), "{error:#}");
    }
}
