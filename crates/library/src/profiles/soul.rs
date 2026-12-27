//! Read and save the profile instructions shared by the profile and bot editors.
use super::*;

pub(crate) fn read_soul(home: &Path) -> Result<String> {
    let file = home.join("SOUL.md");
    match fs::read_to_string(&file) {
        Ok(text) => Ok(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(error).with_context(|| format!("Could not read {}", file.display())),
    }
}

pub(crate) const EDIT_CONFLICT: &str = "These settings changed elsewhere. Copy your edits, then select the profile again or reopen Edit bot.";

/// Both editors hold the same registry lock. For named bots lock_soul
/// delegates to lock_profiles, which also protects edits through the roster.
pub(crate) fn check_soul(home: &Path, saved: &str) -> Result<()> {
    ensure!(read_soul(home)? == saved, "{EDIT_CONFLICT}");
    Ok(())
}

pub(crate) fn write_soul(home: &Path, text: &str) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(home)?;
    file.write_all(text.as_bytes())?;
    file.as_file().sync_all()?;
    file.persist(home.join("SOUL.md"))?;
    Ok(())
}

impl Library {
    /// Read the editor's contents and identity together under the same lock as profile mutations.
    pub fn profile_soul_snapshot(&self, name: &str) -> Result<(String, Option<String>)> {
        let _lock = self.lock_soul(name)?;
        let path = self.profile_path(name)?;
        Library::refuse_incomplete_deletion(&path)?;
        let identity = named_home_identity(&path)?;
        Ok((read_soul(&path)?, identity))
    }

    pub fn profile_soul(&self, name: &str) -> Result<String> {
        self.profile_soul_snapshot(name).map(|(text, _)| text)
    }

    /// Save a profile's SOUL.md. `expected` is the id the editor read when it opened the profile, or
    /// `None` for a caller that read nothing. A missing home is always refused.
    pub fn set_profile_soul(&self, name: &str, text: &str, expected: Option<&str>) -> Result<()> {
        self.save_profile_soul(name, text, expected, None)
    }

    /// Editors pass the exact text they opened. Check it under the mutation lock
    /// so another window cannot save between the comparison and the write.
    pub fn save_profile_soul(
        &self,
        name: &str,
        text: &str,
        expected: Option<&str>,
        saved: Option<&str>,
    ) -> Result<()> {
        let path = self.profile_path(name)?;
        let _lock = self.lock_soul(name)?;
        Library::refuse_incomplete_deletion(&path)?;
        mercury_engine::profile_home::ensure_live(&path, expected)?;
        if let Some(saved) = saved {
            check_soul(&path, saved)?;
            if saved == text {
                return Ok(());
            }
        }
        write_soul(&path, text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simultaneous_profile_and_bot_edits_keep_one_complete_persona() {
        let root = tempfile::tempdir().unwrap();
        let first = Library::open(root.path()).unwrap();
        let second = Library::open(root.path()).unwrap();
        let bot = first.create_bot("Helper", "", "Original", "").unwrap();
        let (saved, identity) = first.profile_soul_snapshot(&bot.name).unwrap();
        let (original, initial) = second.bot_edit_snapshot(&bot.name).unwrap();
        let start = std::sync::Barrier::new(2);
        let (profile, bot_edit) = std::thread::scope(|scope| {
            let contender = scope.spawn(|| {
                start.wait();
                first.save_profile_soul(
                    &bot.name,
                    "From profile",
                    identity.as_deref(),
                    Some(&saved),
                )
            });
            start.wait();
            let result = second.save_bot_edit(&original, &initial, "Updated", "", "", "From bot");
            (contender.join().unwrap(), result)
        });
        let (expected, name, error) = match (profile, bot_edit) {
            (Ok(()), Err(error)) => ("From profile", "Helper", error),
            (Err(error), Ok(_)) => ("From bot", "Updated", error),
            _ => panic!("only one writer can replace the original persona"),
        };
        assert!(error.to_string().contains("changed"));
        let reopened = Library::open(root.path()).unwrap();
        assert_eq!(reopened.bot_soul(&bot.name).unwrap(), expected);
        assert_eq!(reopened.bots().unwrap()[0].display_name, name);
    }

    #[test]
    fn bot_edits_compare_the_roster_fields_too() {
        let root = tempfile::tempdir().unwrap();
        let library = Library::open(root.path()).unwrap();
        let bot = library.create_bot("Helper", "", "Original", "").unwrap();
        let (original, saved) = library.bot_edit_snapshot(&bot.name).unwrap();
        let renamed = library
            .update_bot(&bot.name, "New name", "New description", "!")
            .unwrap();
        let save = |snapshot| library.save_bot_edit(snapshot, &saved, "Helper", "", "", "Edited");
        assert_eq!(save(&original).unwrap_err().to_string(), EDIT_CONFLICT);
        let (current, text) = library.bot_edit_snapshot(&bot.name).unwrap();
        assert_eq!(current.bot, renamed);
        assert_eq!(text, saved);

        save(&current).unwrap();
        assert_eq!(library.bot_soul(&bot.name).unwrap(), "Edited");
    }

    #[test]
    fn a_recreated_bot_rejects_edits_from_its_previous_registration() {
        let root = tempfile::tempdir().unwrap();
        let library = Library::open(root.path()).unwrap();
        let create = || library.create_bot("Helper", "", "Original", "").unwrap();
        let bot = create();
        let (original, saved) = library.bot_edit_snapshot(&bot.name).unwrap();
        library.delete_bot(&bot.name).unwrap();
        let replacement = create();
        let (current, text) = library.bot_edit_snapshot(&bot.name).unwrap();
        assert_eq!(current.bot, replacement);
        assert_ne!(current.id, original.id);
        assert_eq!(text, saved);

        let save = |snapshot| library.save_bot_edit(snapshot, &saved, "Renamed", "", "", "Edited");
        assert_eq!(save(&original).unwrap_err().to_string(), EDIT_CONFLICT);
        // Even if the creation timestamps coincide, only the new registration may save.
        let mut same_details = current.clone();
        same_details.id.clone_from(&original.id);
        assert_eq!(save(&same_details).unwrap_err().to_string(), EDIT_CONFLICT);
        assert_eq!(library.bots().unwrap(), [replacement]);
        assert_eq!(library.bot_soul(&bot.name).unwrap(), saved);
        assert_eq!(save(&current).unwrap().display_name, "Renamed");
        assert_eq!(library.bot_soul(&bot.name).unwrap(), "Edited");
    }

    #[cfg(any(windows, unix))]
    #[test]
    fn a_failed_instruction_replacement_restores_the_bot_details() {
        let root = tempfile::tempdir().unwrap();
        let library = Library::open(root.path()).unwrap();
        let bot = library.create_bot("Helper", "", "Original", "").unwrap();
        let (original, saved) = library.bot_edit_snapshot(&bot.name).unwrap();
        let save = || library.save_bot_edit(&original, &saved, "Changed", "", "", "Edited");
        let home = library.bot_profile(&bot.name).unwrap();
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            // Allow the comparison read, but deny replacement until the handle closes.
            let _held = fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(home.join("SOUL.md"))
                .unwrap();
            assert_eq!(library.bot_soul(&bot.name).unwrap(), saved);
            let error = save().unwrap_err();
            assert!(
                error.downcast_ref::<tempfile::PersistError>().is_some(),
                "{error:#}"
            );
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let permissions = fs::metadata(&home).unwrap().permissions();
            let read_only = fs::Permissions::from_mode(permissions.mode() & !0o222);
            fs::set_permissions(&home, read_only).unwrap();
            // Privileged runners may still write to a read-only directory.
            let can_write = tempfile::NamedTempFile::new_in(&home).is_ok();
            let result = save();
            fs::set_permissions(&home, permissions).unwrap();
            if can_write {
                assert!(result.is_ok());
                return;
            }
            let error = result.unwrap_err();
            let cause = error.downcast_ref::<std::io::Error>().unwrap();
            assert_eq!(cause.kind(), std::io::ErrorKind::PermissionDenied);
        }
        assert_eq!(library.bots().unwrap(), std::slice::from_ref(&bot));
        assert_eq!(library.bot_soul(&bot.name).unwrap(), saved);
        assert_eq!(save().unwrap().display_name, "Changed");
        assert_eq!(library.bot_soul(&bot.name).unwrap(), "Edited");
    }

    #[test]
    fn unreadable_bot_instructions_are_not_an_empty_draft() {
        let root = tempfile::tempdir().unwrap();
        let library = Library::open(root.path()).unwrap();
        let bot = library.create_bot("Helper", "", "Original", "").unwrap();
        let path = library.bot_profile(&bot.name).unwrap().join("SOUL.md");
        let (original, initial) = library.bot_edit_snapshot(&bot.name).unwrap();
        fs::write(&path, [0xff]).unwrap();
        assert!(library.bot_edit_snapshot(&bot.name).is_err());
        assert!(library.bot_soul(&bot.name).is_err());
        assert!(
            library
                .save_bot_edit(&original, &initial, "Updated", "", "", "Replacement")
                .is_err()
        );
        assert_eq!(fs::read(path).unwrap(), [0xff]);
        assert_eq!(library.bots().unwrap(), [bot]);
    }
}
