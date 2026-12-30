//! In-memory review for a local profile. No credentials or database handles are retained.
use super::*;

/// A preview bound to the source files, workspace choices and local library it was made for.
pub struct ProfileReview {
    source: PathBuf,
    destination: PathBuf,
    library_root: PathBuf,
    identity: Option<String>,
    preview: ImportPreview,
    stamps: BTreeMap<PathBuf, Option<Stamp>>,
    missing: BTreeSet<PathBuf>,
    replacements: BTreeMap<PathBuf, PathBuf>,
}

impl ProfileReview {
    /// Prepare a new review after choosing a source or changing a workspace.
    pub fn prepare(
        library: &Library,
        source: &Path,
        choices: &BTreeMap<PathBuf, PathBuf>,
    ) -> Result<Self> {
        let source = source
            .canonicalize()
            .context("Choose an existing source profile folder")?;
        let destination = library.root().canonicalize()?;
        ensure!(
            !source.starts_with(&destination) && !destination.starts_with(&source),
            "Choose separate, non-overlapping source and destination profiles"
        );
        crate::profiles::ensure_separate_databases(&source, &destination)?;
        let stamps = profile_stamps(&source)?;
        let preview = preview_upstream_profile(&source)?;
        ensure!(
            stamps == profile_stamps(&source)?,
            "The source changed. Review the profile again"
        );
        let missing: BTreeSet<_> = preview
            .items
            .iter()
            .filter_map(|item| item.workspace.as_ref())
            .filter(|path| !path.is_dir())
            .cloned()
            .collect();
        let mut replacements = BTreeMap::new();
        for (old, target) in choices {
            ensure!(
                missing.contains(old),
                "The workspace list changed. Review the profile again"
            );
            let target = target
                .canonicalize()
                .context("Choose an existing workspace")?;
            ensure!(target.is_dir(), "Choose a workspace folder");
            replacements.insert(old.clone(), target);
        }
        Ok(Self {
            source,
            destination,
            library_root: library.root().to_owned(),
            identity: library.identity().map(str::to_owned),
            preview,
            stamps,
            missing,
            replacements,
        })
    }

    pub fn preview(&self) -> &ImportPreview {
        &self.preview
    }
    pub fn source(&self) -> &Path {
        &self.source
    }
    pub fn destination(&self) -> &Path {
        &self.destination
    }
    pub fn missing(&self) -> &BTreeSet<PathBuf> {
        &self.missing
    }
    pub fn replacements(&self) -> &BTreeMap<PathBuf, PathBuf> {
        &self.replacements
    }

    /// A completion can arrive after the desktop has switched to another local profile.
    pub fn belongs_to(&self, library: &Library) -> bool {
        library.root() == self.library_root && library.identity() == self.identity.as_deref()
    }

    /// Revalidate the reviewed locations before the importer rechecks the complete preview.
    pub fn apply(&self, library: &Library) -> Result<ProfileImportReport> {
        ensure!(
            self.belongs_to(library) && library.root().canonicalize()? == self.destination,
            "The destination changed. Review the profile again"
        );
        ensure!(
            self.source.canonicalize()? == self.source
                && profile_stamps(&self.source)? == self.stamps,
            "The source changed. Review the profile again"
        );
        for target in self.replacements.values() {
            ensure!(
                target.canonicalize()? == *target && target.is_dir(),
                "A replacement workspace changed. Review the profile again"
            );
        }
        library.import_upstream_profile_with_workspaces(
            &self.source,
            &self.preview,
            &self.replacements,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_review_refuses_a_database_alias_even_in_separate_folders() {
        let fixture = super::super::tests::profile();
        let temp = tempfile::tempdir().unwrap();
        let library = Library::open(temp.path().join("destination")).unwrap();
        let review = ProfileReview::prepare(&library, &fixture.root, &BTreeMap::new()).unwrap();
        let alias = library.root().join("mercury.db-journal");
        std::fs::hard_link(fixture.root.join("state.db"), &alias).unwrap();
        let error = library.import_upstream_profile(&fixture.root, review.preview()).err().expect("database alias");
        assert!(error.to_string().contains("databases must be separate"));
        let error = review.apply(&library).err().expect("database alias");
        assert!(error.to_string().contains("databases must be separate"));
        assert!(ProfileReview::prepare(&library, &fixture.root, &BTreeMap::new()).is_err());
        std::fs::remove_file(alias).unwrap();
    }

    #[test]
    fn a_review_rejects_changed_source_and_destination_before_writing() {
        let fixture = super::super::tests::profile();
        let temp = tempfile::tempdir().unwrap();
        let first = Library::open(temp.path().join("first")).unwrap();
        let second = Library::open(temp.path().join("second")).unwrap();
        assert!(ProfileReview::prepare(&first, temp.path(), &BTreeMap::new()).is_err());
        let review = ProfileReview::prepare(&first, &fixture.root, &BTreeMap::new()).unwrap();
        assert!(review.apply(&second).is_err());
        let db = Connection::open(fixture.root.join("state.db")).unwrap();
        db.execute("UPDATE messages SET content = 'Changed after review'", [])
            .unwrap();
        drop(db);
        assert!(review.apply(&first).is_err());
        assert!(first.sessions(None).unwrap().is_empty());
        assert!(second.sessions(None).unwrap().is_empty());
    }

    #[test]
    fn remap_then_reopen_and_resume_keeps_the_imported_chat_and_project() {
        let fixture = super::super::tests::profile();
        let temp = tempfile::tempdir().unwrap();
        let destination = temp.path().join("library");
        let library = Library::open(&destination).unwrap();
        let old = temp.path().join("absent");
        let new = temp.path().join("local");
        fs::create_dir(&new).unwrap();
        let db = Connection::open(fixture.root.join("state.db")).unwrap();
        db.execute(
            "UPDATE sessions SET cwd = ?1 WHERE id = 'branch'",
            [old.to_str().unwrap()],
        )
        .unwrap();
        drop(db);
        let initial = ProfileReview::prepare(&library, &fixture.root, &BTreeMap::new()).unwrap();
        assert!(initial.missing().contains(&old));
        let choices = BTreeMap::from([(old.clone(), new.clone())]);
        let review = ProfileReview::prepare(&library, &fixture.root, &choices).unwrap();
        assert_eq!(review.replacements()[&old], new.canonicalize().unwrap());
        let report = review.apply(&library).unwrap();
        let project = report
            .projects
            .iter()
            .find(|p| p.path == review.replacements()[&old])
            .unwrap();
        let chat = report
            .conversations
            .iter()
            .find(|c| c.session.project_id.as_ref() == Some(&project.id))
            .unwrap();
        drop(library);
        let reopened = Library::open(&destination).unwrap();
        let fresh = ProfileReview::prepare(&reopened, &fixture.root, &choices).unwrap();
        let retried = fresh.apply(&reopened).unwrap();
        assert_eq!(report.conversations.len(), retried.conversations.len());
        assert!(retried.conversations.iter().any(|c| c.already_imported
            && c.session.id == chat.session.id
            && c.session.project_id == chat.session.project_id));
    }

    #[test]
    fn a_review_belongs_only_to_the_library_it_prepared_for() {
        let fixture = super::super::tests::profile();
        let temp = tempfile::tempdir().unwrap();
        let library = Library::open(temp.path().join("destination")).unwrap();
        let other = Library::open(temp.path().join("other")).unwrap();
        let review = ProfileReview::prepare(&library, &fixture.root, &BTreeMap::new()).unwrap();
        assert!(review.belongs_to(&library));
        assert!(!review.belongs_to(&other));
    }
}
