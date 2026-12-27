//! Brings the persona, notes and skills of a reviewed profile into Mercury. Files are copied only
//! where the Mercury profile has nothing of its own, and skills wait in a managed-skill review, so
//! nothing imported is used before the operator accepts it.
use super::*;
use mercury_engine::managed_skills::{
    FileEdit, Operation, ProposalOrigin, ProposalSource, ReviewStatus, ReviewSummary, SkillAction, Store,
};

/// What happened to one kept persona, note or skill.
pub(super) enum Staged {
    /// Copied into the Mercury profile, or already there unchanged.
    Copied(PreviewItem),
    /// Waiting in a managed-skill review; it is used once that review is accepted.
    Review(PreviewItem, ReviewSummary),
    /// A paused routine in Mercury, by its id.
    Routine(PreviewItem, String),
    /// Not brought over; the item's reason says what the operator should do.
    Pending(PreviewItem),
}

impl Library {
    pub(super) fn stage_profile_files(
        &self,
        root: &Path,
        preview: &ImportPreview,
    ) -> Result<Vec<Staged>> {
        let mut staged = vec![];
        for item in preview
            .items
            .iter()
            .filter(|item| item.disposition != Disposition::Skip)
        {
            staged.push(match item.kind {
                PreviewKind::Persona | PreviewKind::Memory => {
                    memory::copy_reviewed(self, root, item, preview)?
                }
                PreviewKind::Skill => self.propose_skill(root, item)?,
                _ => continue,
            });
        }
        staged.extend(self.stage_routines(root, preview)?);
        staged.extend(self.stage_settings(root, preview)?);
        Ok(staged)
    }


    /// Stage one skill folder as a managed-skill review. The same folder proposed again returns
    /// its first review instead of a second one.
    fn propose_skill(&self, root: &Path, item: &PreviewItem) -> Result<Staged> {
        let relative = item
            .origin
            .strip_prefix("upstream:skill:")
            .context("A skill in the preview has no folder")?;
        let pending = |reason: String| {
            Ok(Staged::Pending(PreviewItem {
                reason,
                ..item.clone()
            }))
        };
        let name = preview::managed_skill_name(relative).to_owned();
        let files = match skill_files(&root.join(relative)) {
            Ok(files) => files,
            Err(error) => return pending(format!("Not staged: {error:#}")),
        };
        let store = Store::new(self.root());
        if let Ok(existing) = store.read_snapshot(&name) {
            let revision = existing.skill.revision;
            let origin = existing.skill.origin;
            let current = format!("managed skill {name} (revision {revision}, origin {origin})");
            return if existing.files == files {
                Ok(Staged::Copied(PreviewItem {
                    reason: format!("The files match the existing {current}. Mercury kept it without a new review."),
                    ..item.clone()
                }))
            } else {
                pending(format!(
                    "Mercury already has a {current}. The incoming files differ, so the existing skill is unchanged. To import a separate copy, give its folder and the name in SKILL.md the same new name."
                ))
            };
        }
        let operation = Operation {
            name: name.clone(),
            action: SkillAction::Create,
            expected_revision: None,
            files: files
                .into_iter()
                .map(|(path, content)| FileEdit::Put { path, content })
                .collect(),
        };
        let key =
            hex_digest(format!("hermes-profile-import\0{}\0{relative}", root.display()).as_bytes());
        let fingerprint = hex_digest(&serde_json::to_vec(&operation)?);
        let source = ProposalSource { origin: ProposalOrigin::ProfileImport, session_id: None };
        match store.propose_command_from(&key, &fingerprint, vec![operation], source) {
            Ok(review) => match review.status {
                ReviewStatus::Pending => Ok(Staged::Review(item.clone(), review)),
                ReviewStatus::Rejected => pending(format!("The import review for {name} was rejected. The skill stays inactive.")),
                ReviewStatus::Approved => pending(format!("The earlier import of {name} was approved. Check the managed library before restoring it.")),
            },
            Err(error) => pending(format!("Not staged: {error:#}")),
        }
    }
}

/// The text files of a skill folder, keyed by their `/`-joined path inside it.
fn skill_files(folder: &Path) -> Result<BTreeMap<String, String>> {
    let mut files = BTreeMap::new();
    let mut pending = vec![(folder.to_path_buf(), 0)];
    while let Some((directory, depth)) = pending.pop() {
        ensure!(
            fs::symlink_metadata(&directory)?.is_dir(),
            "A skill must be a regular folder. Replace linked folders before importing"
        );
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            ensure!(
                kind.is_dir() || kind.is_file(),
                "Replace linked or special entries with regular files and folders before importing"
            );
            if kind.is_dir() {
                ensure!(depth < 4, "the skill has more than four folder levels");
                pending.push((entry.path(), depth + 1));
            } else {
                let path = entry.path();
                let key = path
                    .strip_prefix(folder)?
                    .components()
                    .map(|part| part.as_os_str().to_string_lossy())
                    .collect::<Vec<_>>()
                    .join("/");
                ensure!(files.len() < 64, "the skill has more than 64 files");
                ensure!(
                    entry.metadata()?.len() <= 64 * 1024,
                    "{key} is larger than 64 KiB"
                );
                let text = String::from_utf8(fs::read(&path)?)
                    .map_err(|_| anyhow::anyhow!("{key} is not text"))?;
                files.insert(key, text);
            }
        }
    }
    Ok(files)
}

fn hex_digest(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut hex = String::with_capacity(64);
    for byte in ring::digest::digest(&ring::digest::SHA256, bytes).as_ref() {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

#[cfg(test)]
mod tests;
