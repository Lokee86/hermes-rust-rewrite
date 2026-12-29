//! Why a durable write failed, in terms a person can act on.
//!
//! A failed write reaches a client or a warning through several paths: the gateway's streamed-reply
//! notice, the delegation ledger's recovery report, the usage log's warning. They share this one
//! classification so a full disk, a locked store and a read-only folder read the same wherever the
//! failure surfaces. An error nothing recognizes stays `Unavailable` rather than claiming a cause.

/// Why a durable write failed, in terms a person can act on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Cause {
    DiskFull,
    Locked,
    ReadOnly,
    Corrupt,
    Unavailable,
}

impl Cause {
    /// Stable identifier a client may key its own UI on.
    pub fn code(self) -> &'static str {
        match self {
            Self::DiskFull => "disk_full",
            Self::Locked => "storage_locked",
            Self::ReadOnly => "storage_readonly",
            Self::Corrupt => "storage_corrupt",
            Self::Unavailable => "storage_unavailable",
        }
    }

    /// What the reader can do about it. Never promises that the reply can be recovered.
    pub fn action(self) -> &'static str {
        match self {
            Self::DiskFull => "Free disk space on the profile volume.",
            Self::Locked => "Wait for the other process using this profile.",
            Self::ReadOnly => "Check that this profile's folder is writable.",
            Self::Corrupt => "Check the profile database for damage before continuing.",
            Self::Unavailable => "Check this profile's storage access.",
        }
    }
}

fn capacity_error(text: &str) -> bool {
    // Match standalone codes. Substrings like "edquot" occur in unrelated words
    // and filenames, and a path containing "full" need not explain a disk I/O error.
    let separator = |ch: char| !ch.is_alphanumeric() && ch != '_';
    let phrases = [
        "no space left", "no space available", "not enough space on the disk",
        "disk quota exceeded", "disk full", "disk is full",
    ];
    text == "no space"
        || text.split(separator).any(|word| matches!(word, "enospc" | "edquot" | "sqlite_full"))
        || phrases.iter().any(|phrase| {
            text.match_indices(*phrase).any(|(start, found)| {
                text[..start].chars().next_back().is_none_or(separator)
                    && text[start + found.len()..].chars().next().is_none_or(separator)
            })
        })
}

/// Classify a failed durable write. Storage errors arrive wrapped in context, so the whole chain is
/// read; an error nothing recognizes stays `Unavailable` rather than claiming a cause.
pub fn cause(error: &anyhow::Error) -> Cause {
    use rusqlite::ErrorCode;
    use std::io::ErrorKind;

    for error in error.chain() {
        if let Some(io) = error.downcast_ref::<std::io::Error>() {
            match io.kind() {
                ErrorKind::StorageFull | ErrorKind::QuotaExceeded => return Cause::DiskFull,
                ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem => return Cause::ReadOnly,
                ErrorKind::WouldBlock => return Cause::Locked,
                _ => {}
            }
        }
        if let Some(code) = error.downcast_ref::<rusqlite::Error>().and_then(|e| e.sqlite_error_code()) {
            match code {
                ErrorCode::DiskFull => return Cause::DiskFull,
                ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked => return Cause::Locked,
                ErrorCode::ReadOnly | ErrorCode::PermissionDenied => return Cause::ReadOnly,
                ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase => return Cause::Corrupt,
                _ => {}
            }
        }
    }
    // An outer context may include arbitrary folder names such as "blocked".
    // A rusqlite failure's message is on its own layer while source() points at the
    // bare SQLite code, so read that message rather than only the root cause.
    let text = error.chain().find_map(|layer| match layer.downcast_ref::<rusqlite::Error>() {
        Some(rusqlite::Error::SqliteFailure(_, Some(message))) => Some(message.to_ascii_lowercase()),
        _ => None,
    }).unwrap_or_else(|| error.root_cause().to_string().to_ascii_lowercase());
    if text.contains("is locked") {
        return Cause::Locked;
    }
    if capacity_error(&text) {
        return Cause::DiskFull;
    }
    if text.contains("readonly") || text.contains("read-only") || text.contains("permission denied") {
        return Cause::ReadOnly;
    }
    if text.contains("malformed") || text.contains("not a database") {
        return Cause::Corrupt;
    }
    Cause::Unavailable
}

/// One report naming the operation that failed and the recovery for its cause. A person reading a
/// warning or a terminal error gets what did not happen and what to do about it, never a cause the
/// error does not prove.
pub fn refused(operation: &str, error: &anyhow::Error) -> String {
    format!("{operation}. {}", cause(error).action())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_operation_names_itself_and_the_action_for_its_cause() {
        let full = anyhow::anyhow!("No space left on device (os error 28)").context("Could not save");
        assert_eq!(
            refused("Could not save the recovered conversation delegations", &full),
            "Could not save the recovered conversation delegations. Free disk space on the profile volume."
        );
        let unknown = anyhow::anyhow!("something else broke");
        assert_eq!(
            refused("Could not record token usage for this request", &unknown),
            "Could not record token usage for this request. Check this profile's storage access."
        );
        assert_eq!(cause(&full), Cause::DiskFull);
    }

    const CAUSES: [Cause; 5] = [
        Cause::DiskFull,
        Cause::Locked,
        Cause::ReadOnly,
        Cause::Corrupt,
        Cause::Unavailable,
    ];

    #[test]
    fn every_cause_keeps_its_own_code_and_action() {
        let codes: Vec<_> = CAUSES.iter().map(|cause| cause.code()).collect();
        assert_eq!(
            codes,
            ["disk_full", "storage_locked", "storage_readonly", "storage_corrupt", "storage_unavailable"]
        );
        let actions: Vec<_> = CAUSES.iter().map(|cause| cause.action()).collect();
        assert_eq!(
            actions,
            [
                "Free disk space on the profile volume.",
                "Wait for the other process using this profile.",
                "Check that this profile's folder is writable.",
                "Check the profile database for damage before continuing.",
                "Check this profile's storage access.",
            ]
        );
    }

    fn io(kind: std::io::ErrorKind) -> anyhow::Error {
        anyhow::Error::new(std::io::Error::new(kind, "opaque failure"))
            .context("Could not save the conversation")
    }

    fn text(message: &str) -> Cause {
        cause(&anyhow::anyhow!("{message}").context("Could not save the conversation"))
    }

    #[test]
    fn io_kinds_name_the_cause_before_any_message() {
        use std::io::ErrorKind;
        assert_eq!(cause(&io(ErrorKind::StorageFull)), Cause::DiskFull);
        assert_eq!(cause(&io(ErrorKind::PermissionDenied)), Cause::ReadOnly);
        assert_eq!(cause(&io(ErrorKind::ReadOnlyFilesystem)), Cause::ReadOnly);
        assert_eq!(cause(&io(ErrorKind::WouldBlock)), Cause::Locked);
        assert_eq!(cause(&io(ErrorKind::Other)), Cause::Unavailable);
        let wrapped = io(ErrorKind::StorageFull).context("could not save blocked/profile");
        assert_eq!(cause(&wrapped), Cause::DiskFull);
        assert_eq!(text("request blocked"), Cause::Unavailable);
    }

    #[test]
    fn quota_failures_do_not_depend_on_the_system_language() {
        let error = io(std::io::ErrorKind::QuotaExceeded).context("database is locked");
        assert_eq!(cause(&error), Cause::DiskFull);
        assert_eq!(cause(&error).code(), "disk_full");
        assert_eq!(refused("Write failed", &error), "Write failed. Free disk space on the profile volume.");
    }

    #[test]
    fn recognize_capacity_codes_without_guessing_from_paths_or_unrelated_errors() {
        for message in ["ENOSPC", "write failed (EDQUOT)", "SQLITE_FULL", "Not enough space on the disk"] {
            assert_eq!(text(message), Cause::DiskFull, "{message}");
        }
        for message in [
            "disk I/O error opening /backup/full.db",
            "disk operation failed in fully_cached",
            "disk fully initialized",
            "no space between arguments",
            "failed to load savedQuotes",
            "loading sqlite_fulltext extension failed",
            "ENOSPCounter unavailable",
        ] {
            assert_eq!(text(message), Cause::Unavailable, "{message}");
        }
    }

    #[test]
    fn typed_causes_inside_wrappers_survive_context() {
        let directory = tempfile::tempdir().unwrap();
        let file = tempfile::NamedTempFile::new_in(directory.path()).unwrap();
        let persist = tempfile::PersistError {
            error: std::io::Error::new(std::io::ErrorKind::StorageFull, "opaque failure"),
            file,
        };
        let wrapped = anyhow::Error::new(persist).context("Could not save the conversation");
        assert_eq!(cause(&wrapped), Cause::DiskFull);
        assert_eq!(
            refused("Could not save the conversation", &wrapped),
            "Could not save the conversation. Free disk space on the profile volume."
        );

        #[derive(Debug)]
        struct Opaque(rusqlite::Error);
        impl std::fmt::Display for Opaque {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("opaque failure")
            }
        }
        impl std::error::Error for Opaque {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }
        let mut failure = rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL);
        failure.extended_code = 0;
        let failed = rusqlite::Error::SqliteFailure(failure, Some("opaque failure".into()));
        assert_eq!(
            cause(&anyhow::Error::new(Opaque(failed)).context("Could not save the conversation")),
            Cause::DiskFull
        );
    }

    #[test]
    fn a_sqlite_message_is_read_even_when_its_source_is_the_bare_code() {
        let mut failure = rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT_TRIGGER);
        failure.extended_code = 0;
        let failed = rusqlite::Error::SqliteFailure(failure, Some("database or disk is full".into()));
        assert_eq!(
            cause(&anyhow::Error::new(failed).context("Could not save the conversation")),
            Cause::DiskFull
        );
        assert_eq!(
            cause(&anyhow::anyhow!("opaque failure").context("profile under /disk/full")),
            Cause::Unavailable
        );
        assert_eq!(text("request blocked"), Cause::Unavailable);
    }

    #[test]
    fn sqlite_codes_survive_context_without_an_english_message() {
        use rusqlite::ffi::{SQLITE_BUSY, SQLITE_CORRUPT, SQLITE_FULL, SQLITE_IOERR, SQLITE_LOCKED, SQLITE_NOTADB, SQLITE_PERM, SQLITE_READONLY};
        for (code, expected) in [
            (SQLITE_FULL, Cause::DiskFull),
            (SQLITE_BUSY, Cause::Locked),
            (SQLITE_LOCKED, Cause::Locked),
            (SQLITE_READONLY, Cause::ReadOnly),
            (SQLITE_PERM, Cause::ReadOnly),
            (SQLITE_CORRUPT, Cause::Corrupt),
            (SQLITE_NOTADB, Cause::Corrupt),
            (SQLITE_IOERR, Cause::Unavailable),
        ] {
            let mut failure = rusqlite::ffi::Error::new(code);
            failure.extended_code = 0;
            let failed = rusqlite::Error::SqliteFailure(failure, Some("opaque failure".into()));
            assert_eq!(cause(&anyhow::Error::new(failed).context("profile unavailable")), expected);
        }
    }

    #[test]
    fn cause_text_names_the_cause_without_flooring_every_error_to_one() {
        assert_eq!(text("database is locked"), Cause::Locked);
        assert_eq!(text("database table is locked"), Cause::Locked);
        assert_eq!(text("database or disk is full"), Cause::DiskFull);
        assert_eq!(text("no space left on device"), Cause::DiskFull);
        assert_eq!(text("disk full"), Cause::DiskFull);
        assert_eq!(text("SQLITE_FULL: database or disk is full"), Cause::DiskFull);
        assert_eq!(text("Disk quota exceeded"), Cause::DiskFull);
        assert_eq!(text("edquot: write failed"), Cause::DiskFull);
        assert_eq!(text("a buffer is full"), Cause::Unavailable);
        assert_eq!(text("attempt to write a readonly database"), Cause::ReadOnly);
        assert_eq!(text("read-only file system"), Cause::ReadOnly);
        assert_eq!(text("permission denied"), Cause::ReadOnly);
        assert_eq!(text("database disk image is malformed"), Cause::Corrupt);
        assert_eq!(text("file is not a database"), Cause::Corrupt);
        assert_eq!(text("disk I/O error"), Cause::Unavailable);
        assert_eq!(text("something else broke"), Cause::Unavailable);
    }
}
