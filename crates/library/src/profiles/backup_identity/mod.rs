#[cfg(unix)]
#[path = "unix.rs"]
mod platform;
#[cfg(windows)]
#[path = "native.windows.rs"]
mod platform;

pub(crate) use platform::open_backup_directory;
pub(super) use platform::{Candidate, FileIdentity};
use std::{
    io::{self, ErrorKind},
    path::Path,
};

/// A name is used only to find each protected file, never to identify another name for it.
pub(super) struct ProtectedFiles(Vec<platform::ProtectedFile>);

impl ProtectedFiles {
    pub(super) fn load(paths: impl IntoIterator<Item = impl AsRef<Path>>) -> io::Result<Self> {
        let paths = paths.into_iter();
        let mut protected = Vec::with_capacity(paths.size_hint().0);
        for path in paths {
            let path = path.as_ref();
            match platform::protected_file(path) {
                Ok(Some(file)) => protected.push(file),
                // SQLite companions need not exist, and may just have been removed.
                Ok(None) => (),
                Err(error) => {
                    return Err(io::Error::new(error.kind(), format!("{}: {error}", path.display())));
                }
            }
        }
        Ok(Self(protected))
    }

    pub(super) fn overlaps(&self, other: &Self) -> bool {
        other.0.iter().any(|file| self.contains(file.identity))
    }

    fn contains(&self, identity: FileIdentity) -> bool {
        self.0.iter().any(|file| file.identity == identity)
    }

    /// Return the same open regular file that was compared, so the writer need not reopen its path.
    pub(super) fn open_candidate(&self, path: &Path) -> io::Result<Option<Candidate>> {
        platform::open_candidate(path, |identity| self.contains(identity))
    }

    /// A symlink itself has no protected contents. If it resolves to a known protected file,
    /// omit it too; an unresolvable link can still be stored as a link, without reading its target.
    pub(super) fn matches_symlink_target(&self, path: &Path) -> bool {
        !self.0.is_empty()
            && platform::protected_file(path)
                .is_ok_and(|file| file.is_some_and(|file| self.contains(file.identity)))
    }
}

pub(self) fn optional_path<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, File};

    #[test]
    fn optional_paths_only_omit_missing_files() {
        assert_eq!(optional_path(Ok(42)).unwrap(), Some(42));
        assert_eq!(optional_path::<()>(Err(ErrorKind::NotFound.into())).unwrap(), None);
        let error = optional_path::<()>(Err(ErrorKind::PermissionDenied.into())).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::PermissionDenied);
    }

    #[test]
    fn keeps_independent_files_and_skips_protected_identity() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let sentinel = root.join("sentinel.txt");
        let user_dir = root.join("notes");
        let alias_dir = root.join("reference");
        fs::create_dir(&user_dir).unwrap();
        fs::create_dir(&alias_dir).unwrap();
        fs::write(&sentinel, "inert sentinel text").unwrap();
        fs::write(user_dir.join("sentinel.txt"), "ordinary same-named text").unwrap();
        fs::write(user_dir.join("sentinel.txt.notes"), "ordinary near-named text").unwrap();
        fs::hard_link(&sentinel, alias_dir.join("sentinel.txt.notes")).unwrap();
        let ordinary_link = user_dir.join("linked-note.txt");
        fs::hard_link(user_dir.join("sentinel.txt"), &ordinary_link).unwrap();

        let protected = ProtectedFiles::load([sentinel.clone(), root.join("absent.txt")]).unwrap();
        assert!(protected.open_candidate(&sentinel).unwrap().is_none());
        let ordinary_key = |path: &Path| {
            let mut candidate = protected.open_candidate(path).unwrap().expect("independent file");
            let metadata = candidate.as_file_mut().metadata().unwrap();
            candidate.hardlink_key(&metadata).unwrap()
        };
        let key = ordinary_key(&user_dir.join("sentinel.txt")).expect("multiply linked ordinary file");
        assert_eq!(ordinary_key(&ordinary_link), Some(key));
        assert_eq!(ordinary_key(&user_dir.join("sentinel.txt.notes")), None);
        assert!(protected.open_candidate(&alias_dir.join("sentinel.txt.notes")).unwrap().is_none());

        let case_variant = root.join("SENTINEL.TXT");
        match File::create_new(&case_variant) {
            Ok(_) => assert!(protected.open_candidate(&case_variant).unwrap().is_some()),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                assert!(protected.open_candidate(&case_variant).unwrap().is_none());
            }
            Err(error) => panic!("could not create the case-variant fixture: {error}"),
        }
    }
}
