//! Bounded storage checks for periodic readiness samples.
use super::*;

/// Where the catalog and chat directories stood when the store was last
/// validated. It holds no catalog data; only a change invalidates it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StorageMark {
    root: PathBuf,
    revision: i64,
    database_modified: std::time::SystemTime,
    wal: Option<(u64, std::time::SystemTime)>,
    sessions_modified: std::time::SystemTime,
}

impl Library {
    /// Confirm the store is readable, loading and validating the catalog only
    /// when it changed since `validated`. A failed check drops `validated`.
    pub fn probe_storage(&self, validated: &mut Option<StorageMark>) -> Result<()> {
        let result = self.check_storage(validated);
        if result.is_err() {
            *validated = None;
        }
        result
    }

    fn check_storage(&self, validated: &mut Option<StorageMark>) -> Result<()> {
        let mark = self.storage_mark()?;
        if validated.as_ref() != Some(&mark) {
            self.projects()?;
            *validated = Some(mark);
        }
        Ok(())
    }

    /// The catalog revision, lock file access and chat directory listing are
    /// constant work, independent of how many chats the profile holds.
    fn storage_mark(&self) -> Result<StorageMark> {
        OpenOptions::new().read(true).write(true).create(true).truncate(false).open(self.root.join("library.lock"))?;
        let revision = db::document_revision(&self.root, CATALOG)?
            .context("The native conversation catalog is missing")?;
        let sessions = fs::symlink_metadata(self.root.join("sessions"))?;
        ensure!(sessions.file_type().is_dir(), "The library sessions directory is missing or damaged");
        // External SQLite writes can change a record without advancing our revision.
        // While a connection remains open, the only new bytes may be in the WAL.
        Ok(StorageMark {
            root: self.root.clone(),
            revision,
            database_modified: fs::metadata(self.root.join(db::FILE))?.modified()?,
            wal: wal_stamp(&self.root.join("mercury.db-wal"))?,
            sessions_modified: sessions.modified()?,
        })
    }
}

fn wal_stamp(path: &Path) -> Result<Option<(u64, std::time::SystemTime)>> {
    match fs::symlink_metadata(path) {
        Ok(file) => Ok(Some((file.len(), file.modified()?))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
std::thread_local! {
    pub(crate) static DIRECTORY_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests;
