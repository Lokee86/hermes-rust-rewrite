//! The stock Teams plugin stores human authorization in the shared Reliquary policy catalog.
use anyhow::{Context, Result, ensure};
use reliquary_governance::{
    MemberId, PolicyCatalog, PolicyChange, PolicyMutation, PolicyRevision, ProfileConfig,
    ProfileId, RequestId, ScopeDefinition, ScopeId, ScopeKind, VerifiedIdentity,
};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

fn catalog_path(path: &Path) -> Result<PathBuf> {
    let name = path
        .file_name()
        .context("The Teams catalog path needs a filename")?;
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    // Resolve directory aliases without following a symlink at the catalog filename.
    Ok(directory
        .canonicalize()
        .context("Could not resolve the Teams catalog directory")?
        .join(name))
}

pub fn load(path: &Path) -> Result<Option<PolicyCatalog>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            ensure!(
                metadata.file_type().is_file(),
                "The Teams catalog must be a regular file"
            );
            let path = catalog_path(path)?;
            Ok(Some(PolicyCatalog::open(
                &path,
                PolicyCatalog::profile_at(&path)?,
            )?))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("Could not open the Teams policy catalog"),
    }
}

/// Provision the local profile once a trusted gateway owner has been verified.
pub fn initialize(
    path: &Path,
    issuer: &str,
    owner: VerifiedIdentity,
    profile: ProfileId,
    general: ScopeId,
) -> Result<PolicyCatalog> {
    let path = catalog_path(path)?;
    let directory = path
        .parent()
        .context("The Teams catalog path needs a parent")?;
    let install = tempfile::tempdir_in(directory)?;
    let staged = install.path().join("governance.sqlite3");
    let policy = PolicyCatalog::create(
        &staged,
        ProfileConfig {
            id: profile,
            owner: MemberId::new(),
            owner_identity: owner,
            trusted_issuers: BTreeSet::from([issuer.to_owned()]),
            teams_enabled: false,
        },
    )?;
    let recovery = policy.trusted_recovery_actor()?;
    policy.apply(
        &recovery,
        &PolicyMutation {
            request_id: RequestId::new(),
            expected_revision: PolicyRevision(0),
            changes: vec![PolicyChange::SetScope {
                scope: general,
                definition: ScopeDefinition {
                    name: "General".to_owned(),
                    kind: ScopeKind::General,
                    rels: BTreeSet::new(),
                },
            }],
        },
    )?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&staged, fs::Permissions::from_mode(0o600))?;
    }
    match fs::symlink_metadata(&path) {
        Ok(_) => anyhow::bail!("A Teams policy catalog is already present"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("Could not check the Teams policy catalog"),
    }
    publish_catalog(&staged, &path)?;
    Ok(PolicyCatalog::open(&path, profile)?)
}

fn publish_catalog(staged: &Path, path: &Path) -> Result<()> {
    // Staging is on the same filesystem. Linking publishes atomically without
    // replacing a catalog installed after the destination's absence was checked.
    fs::hard_link(staged, path).context("Could not install the Teams policy catalog")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initializes_only_after_checking_the_catalog_path() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("invalid\0.sqlite3");
        let issuer = "https://accounts.google.com";
        let owner = VerifiedIdentity::from_verified_claims(issuer, "owner");
        let error = initialize(
            &path,
            issuer,
            owner,
            ProfileId::new(),
            ScopeId::from_bytes([1; 16]),
        )
        .err()
        .expect("the catalog filename is invalid");
        assert_eq!(
            error.to_string(),
            "Could not check the Teams policy catalog"
        );
    }

    #[test]
    fn catalog_publication_preserves_a_later_installation() {
        let root = tempfile::tempdir().unwrap();
        let staged = root.path().join("candidate.sqlite3");
        let path = root.path().join("governance.sqlite3");
        let issuer = "https://accounts.google.com";
        let owner = VerifiedIdentity::from_verified_claims(issuer, "owner");
        let candidate = ProfileId::new();
        let winner = ProfileId::new();
        let general = ScopeId::from_bytes([1; 16]);

        initialize(&staged, issuer, owner.clone(), candidate, general).unwrap();
        assert_eq!(
            fs::symlink_metadata(&path).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
        // A competing setup wins after the candidate's destination check.
        initialize(&path, issuer, owner, winner, general).unwrap();
        let installed = fs::read(&path).unwrap();

        let error = publish_catalog(&staged, &path).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Could not install the Teams policy catalog"
        );
        assert_eq!(fs::read(&path).unwrap(), installed);
        assert_eq!(load(&path).unwrap().unwrap().profile(), winner);
        assert_eq!(load(&staged).unwrap().unwrap().profile(), candidate);
    }

    #[cfg(unix)]
    #[test]
    fn catalog_accepts_directory_aliases_and_rejects_catalog_file_aliases() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let profile_dir = root.path().join("profile");
        fs::create_dir(&profile_dir).unwrap();
        let alias = root.path().join("alias");
        symlink(&profile_dir, &alias).unwrap();
        let path = alias.join("governance.sqlite3");
        let issuer = "https://accounts.google.com";
        let owner = VerifiedIdentity::from_verified_claims(issuer, "owner");
        let profile = ProfileId::new();
        let general = ScopeId::from_bytes([1; 16]);

        initialize(&path, issuer, owner.clone(), profile, general).unwrap();
        assert_eq!(load(&path).unwrap().unwrap().profile(), profile);

        let linked_file = alias.join("linked.sqlite3");
        symlink(&path, &linked_file).unwrap();
        assert!(load(&linked_file).is_err());

        let dangling_file = alias.join("dangling.sqlite3");
        symlink("missing.sqlite3", &dangling_file).unwrap();
        assert!(initialize(&dangling_file, issuer, owner, profile, general).is_err());
        assert!(fs::symlink_metadata(&dangling_file).unwrap().is_symlink());
    }
}
