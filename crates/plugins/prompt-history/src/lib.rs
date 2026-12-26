//! Optional, local-owner prompt recall. The gateway authenticates the caller and
//! supplies the profile root. This store never opens a transcript or a draft.
use anyhow::{Result, ensure};
use fs2::FileExt;
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read, Seek, SeekFrom, Write},
    path::Path,
};
#[cfg(windows)]
#[path = "permissions.windows.rs"]
mod windows;
use uuid::Uuid;

/// Profile-relative file name shared with prompt_toolkit clients.
pub const HISTORY: &str = ".hermes_history";
const PREFERENCE: &str = ".mercury-prompt-recall";
const LOCK: &str = ".mercury-prompt-recall.lock";
const MAX_BYTES: usize = 2 * 1024 * 1024;
const MAX_CHARS: usize = 2_000;
pub const MAX_ENTRIES: usize = 1_000;

/// Each opt-in gets a fresh identity, including when the same owner re-enables
/// recall while a previous request is still in flight.
pub fn consent(root: &Path) -> Option<Uuid> {
    let file = open(&root.join(PREFERENCE), false).ok()?;
    let mut bytes = [0; 16];
    if file.metadata().ok()?.len() != bytes.len() as u64 {
        return None;
    }
    (&file).read_exact(&mut bytes).ok()?;
    Some(Uuid::from_bytes(bytes))
}

pub fn set_enabled(root: &Path, enabled: bool) -> Result<()> {
    let _lock = lock(root)?;
    let path = root.join(PREFERENCE);
    if enabled {
        replace(&path, Uuid::new_v4().as_bytes())?;
    } else if let Err(error) = fs::remove_file(path)
        && error.kind() != ErrorKind::NotFound
    {
        return Err(error.into());
    }
    Ok(())
}

#[cfg(unix)]
fn has_private_mode(mode: u32) -> bool {
    // Ignore the file type but include set-ID and sticky bits. A read of an
    // already private history file should not change its permissions.
    mode & 0o7777 == 0o600
}

fn open(path: &Path, lock: bool) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(lock).create(lock);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(std::ops::BitOr::bitor(libc::O_NONBLOCK, libc::O_NOFOLLOW));
    }
    #[cfg(windows)]
    windows::configure(&mut options, lock);
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(ErrorKind::InvalidData.into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        // SAFETY: geteuid has no arguments or preconditions.
        if metadata.nlink() != 1 || metadata.uid() != unsafe { libc::geteuid() } {
            return Err(ErrorKind::PermissionDenied.into());
        }
        if !has_private_mode(metadata.mode()) {
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
    }
    #[cfg(windows)]
    windows::protect(&file)?;
    Ok(file)
}

fn lock(root: &Path) -> Result<File> {
    let guard = open(&root.join(LOCK), true)?;
    FileExt::lock_exclusive(&guard)?;
    Ok(guard)
}

fn replace(path: &Path, data: &[u8]) -> Result<()> {
    let dir = path.parent().unwrap();
    #[cfg(not(windows))]
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    #[cfg(windows)]
    let mut file = tempfile::Builder::new().make_in(dir, windows::create)?;
    #[cfg(windows)]
    windows::protect(file.as_file())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(data)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

/// Apply the same credential-shape check to imported and newly submitted text,
/// independently of model request redaction preferences.
pub fn eligible(text: &str) -> bool {
    // Capture redaction recognizes configuration lines. A prompt can also
    // include an assignment halfway through prose or a pasted command.
    static INLINE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(
            r#"(?i)(?:^|[^a-z0-9])(?:api[ _-]?key|(?:client|private|secret)[ _-]?key|"#,
            r#"token|password|passwd|pwd|secret|authorization|credentials?|cookie)"#,
            r#"["']?\s*(?:[:=]|\bis\b)\s*\S|-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----"#,
        ))
        .unwrap()
    });
    !text.trim().is_empty()
        && text.len() <= 4 * MAX_CHARS
        && text.chars().count() <= MAX_CHARS
        && !text
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
        && !INLINE.is_match(text)
        && mercury_engine::native_memory::redact_text(text) == text
        && mercury_engine::memory_capture::redact_source_text(text, &[]) == text
}

fn latest(root: &Path) -> Result<Vec<String>> {
    let mut file = match open(&root.join(HISTORY), false) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let start = file.metadata()?.len().saturating_sub(MAX_BYTES as u64);
    file.seek(SeekFrom::Start(start))?;
    let mut data = Vec::new();
    file.take(MAX_BYTES as u64).read_to_end(&mut data)?;
    // At a cut boundary discard the whole partial entry, even when the cut
    // happened to land between two continuation lines of a secret.
    let records = if start == 0 {
        &data[..]
    } else {
        let Some(boundary) = data.windows(2).position(|pair| pair == b"\n#") else {
            return Ok(Vec::new());
        };
        // Keep the complete separator even when it starts at byte zero.
        &data[boundary..]
    };
    Ok(parse(std::str::from_utf8(records)?))
}

// prompt_toolkit separates entries with a comment and prefixes each line
// (including an empty continuation) with '+'. The file is oldest first.
fn parse(input: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    let mut lines = Vec::new();
    for line in input.lines().rev().chain(std::iter::once("")) {
        if let Some(value) = line.strip_prefix('+') {
            lines.push(value);
            continue;
        }
        if lines.is_empty() {
            continue;
        }
        lines.reverse();
        let entry = lines.join("\n");
        lines.clear();
        let text = entry.trim();
        if !seen.contains(text) && eligible(text) {
            seen.insert(text.to_owned());
            result.push(text.to_owned());
            if result.len() == MAX_ENTRIES {
                break;
            }
        }
    }
    result
}

fn encode(entries: &[String]) -> Vec<u8> {
    let mut size = 0;
    let mut records = Vec::new();
    for entry in entries {
        let mut record = String::from("\n# Mercury\n");
        for line in entry.split('\n') {
            record.push('+');
            record.push_str(line);
            record.push('\n');
        }
        size += record.len();
        if size > MAX_BYTES {
            break;
        }
        records.push(record);
    }
    records.reverse();
    records.concat().into_bytes()
}

fn guard(root: &Path, expected: Uuid) -> Result<File> {
    ensure!(consent(root) == Some(expected), "Prompt recall changed");
    let guard = lock(root)?;
    ensure!(consent(root) == Some(expected), "Prompt recall changed");
    Ok(guard)
}

pub fn list_for(root: &Path, expected: Uuid) -> Result<Vec<String>> {
    let _lock = guard(root, expected)?;
    latest(root)
}

pub fn add_for(root: &Path, expected: Uuid, text: &str) -> Result<bool> {
    ensure!(
        text.len() <= 4 * MAX_CHARS && text.chars().count() <= MAX_CHARS,
        "Prompt too long"
    );
    let text = text.trim();
    if !eligible(text) {
        return Ok(false);
    }
    let _lock = guard(root, expected)?;
    let mut entries = latest(root)?;
    entries.retain(|entry| entry != text);
    entries.insert(0, text.to_owned());
    entries.truncate(MAX_ENTRIES);
    replace(&root.join(HISTORY), &encode(&entries))?;
    Ok(true)
}

#[cfg(test)]
mod tests;
