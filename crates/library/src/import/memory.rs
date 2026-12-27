//! Transfer only reviewed profile text. A provider's index, keys, backups and
//! permissions stay in its own store, including on a repeated import.
use super::stage::Staged;
use super::*;
use cap_std::{ambient_authority, fs::Dir};
use mercury_engine::{
    db::{Document, open, read_document, write_document},
    memory::MemoryStore,
};
use std::io::{ErrorKind, Write as _};

const PERSONA: &str = "SOUL.md";
const MEMORY: &str = "memories/MEMORY.md";
const USER: &str = "memories/USER.md";
const TEXT_LIMIT: u64 = 8 * 1024 * 1024;

/// Return only fixed portable names. Even the names of provider-owned files
/// can contain private data, so report their presence as a single category.
pub(super) fn profile_files(root: &Path) -> Result<(Vec<&'static str>, bool)> {
    check_root(root)?;
    let mut files = Vec::new();
    if metadata(&root.join(PERSONA))?.is_some() {
        files.push(PERSONA);
    }
    let directory = root.join("memories");
    let Some(folder) = metadata(&directory)? else {
        return Ok((files, false));
    };
    if !folder.is_dir() {
        return Ok((files, true));
    }
    let mut other = false;
    for entry in fs::read_dir(directory)? {
        match entry?.file_name().to_str() {
            Some("MEMORY.md") => files.push(MEMORY),
            Some("USER.md") => files.push(USER),
            _ => other = true,
        }
    }
    Ok((files, other))
}

fn metadata(path: &Path) -> Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn check_root(root: &Path) -> Result<()> {
    ensure!(fs::metadata(root)?.is_dir(), "Select a profile directory");
    Ok(())
}

pub(super) fn config_bytes(root: &Path) -> Result<Option<Vec<u8>>> {
    check_root(root)?;
    if metadata(&root.join("config.yaml"))?.is_none() {
        return Ok(None);
    }
    read_text(root, "config.yaml")
        .context("Could not review config.yaml")
        .map(Some)
}

fn read_text(root: &Path, name: &str) -> Result<Vec<u8>> {
    let dir = Dir::open_ambient_dir(root, ambient_authority())?;
    let path = Path::new(name);
    ensure!(
        dir.canonicalize(path)? == path && dir.symlink_metadata(path)?.is_file(),
        "Expected a regular file inside the selected profile"
    );
    let file = dir.open(path)?;
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "Expected a regular profile file");
    #[cfg(unix)]
    {
        use cap_std::fs::MetadataExt;
        ensure!(metadata.nlink() == 1, "Linked profile files stay in place");
    }
    let mut bytes = Vec::new();
    file.take(TEXT_LIMIT + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= TEXT_LIMIT,
        "Profile text exceeds the 8 MiB limit"
    );
    std::str::from_utf8(&bytes)?;
    ensure!(!bytes.contains(&0), "Profile text contains a null byte");
    Ok(bytes)
}

pub(super) fn opted_out(config: &Value) -> bool {
    if config["memory"]["provider"] == "off" {
        return true;
    }
    config["agent"]["disabled_toolsets"]
        .as_array()
        .is_some_and(|sets| sets.iter().any(|name| name == "memory"))
}

fn provider_notice(config: &Value) -> Option<String> {
    let mut notices = Vec::new();
    let off = opted_out(config);
    if off {
        notices.push("Memory is switched off in the source. A default destination switches off too. No Markdown notes transfer. Check any existing provider choice before starting a chat.".to_owned());
    }
    let stored = config["memory"]["provider"].as_str().unwrap_or_default();
    let id = stored.trim();
    match id {
        "" | "auto" | "notes" | "builtin" => {}
        "off" if stored == "off" => {}
        "reliquary" => notices.push("Reliquary records, approved identity, project grants and shared stores stay with their owners. Enroll and authorize them separately.".into()),
        "external" => notices.push("External memory records and connector credentials stay with their owners. Access requires a separate connection to the designated server.".into()),
        _ if id.starts_with("plugin:") => notices.push("Memory plugin records, settings and credentials stay with the source plugin. Set up the plugin separately to use them.".into()),
        "honcho" | "hindsight" | "supermemory" | "mem0" | "openviking" | "holographic"
        | "byterover" | "retaindb" => notices.push(format!("{id} memory records and credentials stay with the provider. Reconnect it separately to use them.")),
        _ => notices.push("External or plugin memory records and credentials stay with the provider. Choose a supported provider in Memory settings and reconnect it separately.".into()),
    }
    if !off && !notices.is_empty() {
        notices.push("Only enabled Markdown notes can transfer.".into());
    }
    (!notices.is_empty()).then(|| notices.join(" "))
}

fn skipped(origin: &str, label: &str, reason: &str) -> PreviewItem {
    PreviewItem {
        kind: PreviewKind::Memory,
        origin: origin.into(),
        label: label.into(),
        disposition: Disposition::Skip,
        destination: None,
        reason: reason.into(),
        folders: vec![],
        workspace: None,
    }
}

fn disabled(config: &Value, relative: &str) -> bool {
    if relative == PERSONA {
        return false;
    }
    if opted_out(config) {
        return true;
    }
    let flag = if relative == MEMORY {
        "memory_enabled"
    } else {
        "user_profile_enabled"
    };
    matches!(config["memory"].get(flag), Some(value) if value != true)
}

pub(super) fn review(
    root: &Path,
    config_bytes: Option<&[u8]>,
    digests: &mut BTreeMap<String, String>,
    items: &mut Vec<PreviewItem>,
) -> Result<()> {
    let config = config_bytes
        .map(serde_yaml::from_slice::<Value>)
        .transpose();
    let (files, other) = profile_files(root)?;
    if let Ok(Some(config)) = &config
        && let Some(reason) = provider_notice(config)
    {
        items.push(skipped(
            "upstream:memory:provider",
            "Memory provider",
            &reason,
        ));
    }
    if other {
        items.push(skipped("upstream:memory:other", "Other memory files",
            "Only MEMORY.md and USER.md are portable notes. Provider databases, backups, links and other files remain in the source."));
    }
    for name in files {
        let mut item = skipped(
            &format!("upstream:file:{name}"),
            name,
            "Review the source file manually. Import requires a regular UTF-8 file up to 8 MiB without links or null bytes.",
        );
        if name == PERSONA {
            item.kind = PreviewKind::Persona;
        }
        match &config {
            Err(_) if name != PERSONA => {
                item.reason = "Review the invalid configuration before importing notes.".into()
            }
            Ok(Some(config)) if disabled(config, name) => {
                item.reason =
                    "This note store is disabled in the source. Its contents stay there.".into()
            }
            _ => {
                if let Ok(bytes) = read_text(root, name) {
                    digests.insert(name.into(), crate::native_backup::sha256(&bytes));
                    item.disposition = Disposition::Preserve;
                    item.destination = Some(name.into());
                    item.reason = match item.kind {
                        PreviewKind::Persona => "Copy the persona once. Existing instructions and the active identity keep precedence.",
                        _ => "Copy notes once. The destination provider determines whether chats use them.",
                    }.into();
                }
            }
        }
        items.push(item);
    }
    Ok(())
}

pub(super) fn reviewed_bytes(root: &Path, name: &str, preview: &ImportPreview) -> Result<Vec<u8>> {
    let bytes = read_text(root, name).with_context(|| format!("Could not read {name}"))?;
    ensure!(
        preview.profile_text_digests.get(name) == Some(&crate::native_backup::sha256(&bytes)),
        "{name} changed after review. Preview the source profile again"
    );
    Ok(bytes)
}

pub(super) fn copy_reviewed(
    library: &Library,
    root: &Path,
    item: &PreviewItem,
    preview: &ImportPreview,
) -> Result<Staged> {
    let name = match item.destination.as_deref() {
        Some(name @ (PERSONA | MEMORY | USER)) => name,
        _ => anyhow::bail!("The preview holds an unsupported profile file"),
    };
    let bytes = reviewed_bytes(root, name, preview)?;
    let _guard = library.lock_profiles()?;
    let home = library.root();
    Library::refuse_incomplete_deletion(home)?;
    mercury_engine::profile_home::ensure_live(home, library.identity())?;
    let _note = match name.strip_prefix("memories/") {
        Some(file) => Some(MemoryStore::lock_for_import(&home.join("memories"), file)?),
        None => None,
    };
    let target = home.join(name);
    let existing = metadata(&target)?
        .map(|_| {
            read_text(home, name)
                .with_context(|| format!("Could not read the Mercury profile's {name}"))
        })
        .transpose()?;
    let pending = |reason: String| {
        Ok(Staged::Pending(PreviewItem {
            reason,
            ..item.clone()
        }))
    };
    let mut database = open(home)?;
    let receipt = format!("profile-import/text/{name}");
    let imported = read_document(&mut database, &receipt)?.is_some();
    let same = existing.as_ref() == Some(&bytes);
    if !same {
        if imported || existing.as_ref().is_some_and(Vec::is_empty) {
            return pending(format!(
                "Mercury previously received or cleared {name}. Merge it manually to avoid restoring deleted text."
            ));
        }
        if let Some(local) = &existing
            && !std::str::from_utf8(local)?.trim().is_empty()
        {
            return pending(format!(
                "This Mercury profile already has its own {name}. Compare the two and merge them manually."
            ));
        }
    }
    // Record the decision before publishing the file. A crash can require a
    // manual merge but a retry can never repopulate a cleared destination.
    // The receipt holds neither the text nor a hash of a forgotten fact.
    if !imported {
        write_document(
            &mut database,
            &receipt,
            None,
            &Document {
                body: "{}".into(),
                records: vec![],
            },
        )?;
    }
    if !same {
        let mut file =
            tempfile::NamedTempFile::new_in(target.parent().context("Missing profile directory")?)?;
        file.write_all(&bytes)?;
        file.as_file().sync_all()?;
        if let Some(local) = existing {
            ensure!(
                read_text(home, name)? == local,
                "Mercury's {name} changed during import"
            );
            file.persist(target)?;
        } else {
            file.persist_noclobber(target)?;
        }
    }
    Ok(Staged::Copied(item.clone()))
}

#[cfg(test)]
mod tests;
