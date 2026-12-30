//! Applies a reviewed profile preview to a Mercury library: the projects and
//! conversations it keeps, its persona and notes, and its skills as reviews.
//! Other kept items are reported as still pending.
use super::stage::Staged;
use super::*;
use mercury_engine::managed_skills::ReviewSummary;

/// What one profile import brought into the library.
#[derive(Debug, Clone)]
pub struct ProfileImportReport {
    /// One native project per kept upstream project folder, new or reused.
    pub projects: Vec<Project>,
    pub conversations: Vec<ImportReport>,
    /// The persona and note files now in the Mercury profile, and skills it
    /// already held unchanged.
    pub copied: Vec<PreviewItem>,
    /// Skills waiting in a managed-skill review. None is used until its review
    /// is accepted.
    pub reviews: Vec<(PreviewItem, ReviewSummary)>,
    /// Routines now in Mercury, paused, with their Mercury ids. The reason
    /// says what changed, such as a delivery target to choose again.
    pub routines: Vec<(PreviewItem, String)>,
    /// Items that need attention, including unlinked attachments, credentials,
    /// inactive messaging bindings and files requiring a manual merge.
    pub pending: Vec<PreviewItem>,
}

impl Library {
    /// Imports the projects and conversations of the upstream profile at `root`
    /// as `reviewed` describes them.
    ///
    /// The profile is previewed again first and must still match what the
    /// operator reviewed. Running it again reuses the projects and conversations
    /// it created, so later Mercury turns are kept and nothing is duplicated.
    pub fn import_upstream_profile(
        &self,
        root: &Path,
        reviewed: &ImportPreview,
    ) -> Result<ProfileImportReport> {
        self.import_upstream_profile_with_workspaces(root, reviewed, &BTreeMap::new())
    }

    /// Import the reviewed profile with replacement folders for unavailable workspaces.
    pub fn import_upstream_profile_with_workspaces(
        &self,
        root: &Path,
        reviewed: &ImportPreview,
        replacements: &BTreeMap<PathBuf, PathBuf>,
    ) -> Result<ProfileImportReport> {
        let current = preview_upstream_profile(root)?;
        ensure!(
            &current == reviewed,
            "The upstream profile changed after it was previewed. Review the new preview before importing"
        );
        let replacements = replacements.iter().map(|(source, target)| {
            ensure!(
                !source.is_dir() && kept(&current, PreviewKind::Conversation)
                    .any(|item| item.workspace.as_ref() == Some(source)),
                "Only an unavailable workspace from the reviewed plan can be remapped"
            );
            let target = target.canonicalize().context("Choose an existing replacement workspace")?;
            ensure!(target.is_dir(), "The replacement workspace must be a folder");
            Ok((source.clone(), target))
        }).collect::<Result<Vec<_>>>()?;

        // Recheck after the potentially long preview and before the first destination write.
        crate::profiles::ensure_separate_databases(root, self.root())?;
        let mut projects = vec![];
        let mut by_folder = HashMap::new();
        for item in kept(&current, PreviewKind::Project) {
            for folder in &item.folders {
                let project = self.import_project_folder(item, folder)?;
                by_folder.insert(folder.clone(), project.id.clone());
                projects.push(project);
            }
        }
        let remapped: HashSet<_> = replacements.iter().map(|(path, _)| path.clone()).collect();
        for (original, replacement) in replacements {
            let project = match self.projects()?.into_iter().find(|project| project.path == replacement) {
                Some(project) => project,
                None => self.create_project(&replacement, None, false)?,
            };
            by_folder.insert(original, project.id.clone());
            if !projects.iter().any(|existing| existing.id == project.id) {
                projects.push(project);
            }
        }
        let mut conversations = vec![];
        let mut copied_attachments = HashSet::new();
        let sessions: Vec<&PreviewItem> = kept(&current, PreviewKind::Conversation).collect();
        if !sessions.is_empty() {
            let history = UpstreamHistory::open(&root.join("state.db"))?;
            for item in sessions {
                let id = item
                    .origin
                    .strip_prefix("upstream:session:")
                    .context("A conversation in the preview has no upstream session id")?;
                let project = item
                    .workspace
                    .as_ref()
                    .and_then(|folder| by_folder.get(folder))
                    .map(String::as_str);
                let mode = ImportMode::Profile {
                    attachments: &current.attachment_digests,
                    remap_existing: item.workspace.as_ref().is_some_and(|folder| remapped.contains(folder)),
                };
                let (mut report, copied) = self.copy_upstream(&history, id, project, mode)?;
                if project.is_none() && item.workspace.as_ref().is_some_and(|folder| !folder.is_dir()) {
                    report.warnings.push("Choose a replacement for the unavailable workspace, or continue without a project".to_owned());
                }
                copied_attachments.extend(copied);
                conversations.push(report);
            }
        }
        let (mut copied, mut reviews, mut routines, mut pending) = (vec![], vec![], vec![], vec![]);
        for staged in self.stage_profile_files(root, &current)? {
            match staged {
                Staged::Copied(item) => copied.push(item),
                Staged::Review(item, review) => reviews.push((item, review)),
                Staged::Routine(item, id) => routines.push((item, id)),
                Staged::Pending(item) => pending.push(item),
            }
        }
        preview::messaging::report(self.root(), &current, &mut pending);
        pending.extend(current.items.into_iter().filter(|item| {
            if matches!(item.kind, PreviewKind::Persona | PreviewKind::Memory) {
                return item.disposition == Disposition::Skip;
            }
            if item.kind == PreviewKind::Attachment {
                return !item.destination.as_ref().is_some_and(|target| copied_attachments.contains(target));
            }
            item.disposition != Disposition::Skip
                && !matches!(
                    item.kind,
                    PreviewKind::Project
                        | PreviewKind::Conversation
                        | PreviewKind::Continuation
                        | PreviewKind::Skill
                        | PreviewKind::Routine
                        | PreviewKind::Settings
                )
        }));
        Ok(ProfileImportReport {
            projects,
            conversations,
            copied,
            reviews,
            routines,
            pending,
        })
    }

    /// The native project for one upstream project folder. A folder already in
    /// the library keeps its project and the name the operator gave it.
    fn import_project_folder(&self, item: &PreviewItem, folder: &Path) -> Result<Project> {
        let canonical = fs::canonicalize(folder).with_context(|| {
            format!(
                "The project folder {} is no longer available",
                folder.display()
            )
        })?;
        if let Some(existing) = self
            .projects()?
            .into_iter()
            .find(|project| project.path == canonical)
        {
            return Ok(existing);
        }
        let name = if item.folders.len() == 1 {
            item.label.clone()
        } else {
            let leaf = folder
                .file_name()
                .unwrap_or(folder.as_os_str())
                .to_string_lossy();
            format!("{} · {leaf}", item.label)
        };
        self.create_project(folder, Some(&name), false)
            .or_else(|_| self.create_project(folder, None, false))
    }
}

/// The items of `kind` the plan brings into Mercury.
fn kept(preview: &ImportPreview, kind: PreviewKind) -> impl Iterator<Item = &PreviewItem> {
    preview
        .items
        .iter()
        .filter(move |item| item.kind == kind && item.disposition != Disposition::Skip)
}

#[cfg(test)]
mod tests;
