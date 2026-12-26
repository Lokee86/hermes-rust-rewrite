use super::*;
use tempfile::tempdir;

fn list(root: &Path) -> Result<Vec<String>> {
    list_for(root, consent(root).unwrap_or_default())
}

fn add(root: &Path, text: &str) -> Result<bool> {
    add_for(root, consent(root).unwrap_or_default(), text)
}

#[test]
fn disabled_store_does_not_touch_history_and_every_opt_in_is_distinct() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    assert!(list(root).is_err());
    assert!(add(root, "never retained").is_err());
    assert_eq!(fs::read_dir(root)?.count(), 0);
    set_enabled(root, true)?;
    let first = consent(root).unwrap();
    assert!(add(root, "sent")?);
    let before = fs::read(root.join(HISTORY))?;
    set_enabled(root, false)?;
    assert!(list(root).is_err());
    assert!(add(root, "later").is_err());
    assert_eq!(fs::read(root.join(HISTORY))?, before);
    set_enabled(root, true)?;
    assert_ne!(consent(root), Some(first));
    assert!(list_for(root, first).is_err());
    assert!(add_for(root, first, "stale send").is_err());
    assert_eq!(list(root)?, ["sent"]);
    Ok(())
}

#[test]
fn reads_stock_multiline_entries_and_compacts_on_the_next_send() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    set_enabled(root, true)?;
    let path = root.join(HISTORY);
    fs::write(
        &path,
        "\n# 2026-01-01\n+one\n\n# date\r\n+two\r\n+\r\n++plus\r\n\n# date\n+one\n\n# date\n+password=omitted\n",
    )?;
    assert_eq!(list(root)?, ["one", "two\n\n+plus"]);
    assert!(add(root, "  two\n\n+plus  ")?);
    assert_eq!(list(root)?, ["two\n\n+plus", "one"]);
    assert!(!fs::read_to_string(path)?.contains("omitted"));
    Ok(())
}

#[test]
fn credentials_are_refused_before_the_first_write_and_on_import() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    set_enabled(root, true)?;
    for value in [
        "Authorization: Bearer aabbccdd00112233",
        "look at https://name:pass@example.test/api",
        "curl https://example.test/?access_token=private-value",
        "key sk-proj-0123456789abcdef0123456789",
        "run this\nAPI_KEY=example-value",
        "password=not-a-real-password",
        "Outline our next release password=sample-fixture",
        "check this API key: sample-fake-value",
        "Please test token=example-token",
        "run this with access_token=sample",
        "my password is example",
        "header: Bearer abcdefghij",
        "-----BEGIN PRIVATE KEY-----",
        r#"payload {"apiKey":"example"}"#,
        "please verify https://name:pass@example.test:8443/path",
    ] {
        assert!(!add(root, value)?, "credential case {value}");
        assert!(parse(&format!("# fixture\n+{}\n", value.replace('\n', "\n+"))).is_empty());
    }
    assert!(!root.join(HISTORY).exists());
    assert!(add(root, "Explain how to change my password")?);
    let saved = fs::read(root.join(HISTORY))?;
    assert!(!add(root, "secret=sample")?);
    assert_eq!(fs::read(root.join(HISTORY))?, saved);
    Ok(())
}

#[test]
fn bounds_apply_to_unicode_appends_legacy_files_count_and_serialized_bytes() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    set_enabled(root, true)?;
    let limit = "界".repeat(MAX_CHARS);
    assert!(add(root, &limit)?);
    assert!(add(root, &format!("{limit}界")).is_err());
    assert_eq!(list(root)?, [limit]);
    let mut records = String::new();
    for i in 0..=MAX_ENTRIES {
        records.push_str(&format!("# date\n+text {i}\n"));
    }
    let bounded = parse(&records);
    assert_eq!(bounded.len(), MAX_ENTRIES);
    assert_eq!(bounded.last().unwrap(), "text 1");
    let entries: Vec<_> = (0..MAX_ENTRIES)
        .map(|i| format!("{i}{}", "🍓".repeat(1800)))
        .collect();
    let encoded = encode(&entries);
    assert!(encoded.len() <= MAX_BYTES);
    assert!(encoded.starts_with(b"\n# Mercury\n"));
    let restored = parse(std::str::from_utf8(&encoded)?);
    assert!(!restored.is_empty() && restored.len() < entries.len());
    assert_eq!(restored, entries[..restored.len()]);
    let mut oversized = format!("# old\n+{}\n+partial\n", "x".repeat(MAX_BYTES));
    oversized.push_str("# next\n+complete\n");
    fs::write(root.join(HISTORY), oversized)?;
    assert_eq!(list(root)?, ["complete"]);
    Ok(())
}

#[test]
fn two_windows_and_two_owners_with_the_same_profile_name() -> Result<()> {
    let base = tempdir()?;
    let first = base.path().join("one").join("work");
    let other = base.path().join("two").join("work");
    for root in [&first, &other] {
        fs::create_dir_all(root)?;
        set_enabled(root, true)?;
    }
    std::thread::scope(|threads| {
        for prompt in ["first chat", "second chat"] {
            let owner = &first;
            threads.spawn(move || assert!(add(owner, prompt).unwrap()));
        }
    });
    let mut recalled = list(&first)?;
    recalled.sort();
    assert_eq!(recalled, ["first chat", "second chat"]);
    assert!(list(&other)?.is_empty());
    assert!(add(&other, "own conversation")?);
    assert_eq!(list(&other)?, ["own conversation"]);
    assert_eq!(list(&first)?.len(), 2);
    Ok(())
}

#[cfg(unix)]
#[test]
fn owner_only_on_create_read_and_replacement_and_never_follow_links() -> Result<()> {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let dir = tempdir()?;
    let root = dir.path();
    set_enabled(root, true)?;
    let path = root.join(HISTORY);
    let mode = || fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert!(add(root, "first")?);
    assert_eq!(mode(), 0o600);
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
    assert_eq!(list(root)?, ["first"]);
    assert_eq!(mode(), 0o600);
    assert!(add(root, "second")?);
    assert_eq!(mode(), 0o600);
    let original = root.join("separate");
    fs::rename(&path, &original)?;
    let contents = fs::read(&original)?;
    symlink(&original, &path)?;
    assert!(list(root).is_err());
    assert!(add(root, "blocked").is_err());
    fs::remove_file(&path)?;
    fs::hard_link(&original, &path)?;
    assert!(list(root).is_err());
    assert!(add(root, "blocked").is_err());
    assert_eq!(fs::read(original)?, contents);
    Ok(())
}

#[test]
fn a_missing_or_malformed_preference_never_grants_access() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    set_enabled(root, false)?;
    set_enabled(root, true)?;
    let original = consent(root).unwrap();
    let preference = root.join(PREFERENCE);
    for bytes in [vec![0; 15], vec![0; 17]] {
        fs::write(&preference, bytes)?;
        assert!(consent(root).is_none());
        assert!(list_for(root, original).is_err());
        assert!(add_for(root, original, "draft").is_err());
    }
    fs::remove_file(&preference)?;
    fs::create_dir(&preference)?;
    assert!(set_enabled(root, false).is_err());
    assert!(!root.join(HISTORY).exists());
    Ok(())
}

#[test]
fn the_byte_limit_includes_headers_and_keeps_the_last_complete_record() {
    // 512 records of exactly 4 KiB fill the 2 MiB budget. Each prompt
    // uses multibyte characters so it still fits the character limit.
    let mut entries = Vec::new();
    for i in 0..512 {
        let prefix = format!("{i:04}");
        let spare = 4096 - "\n# Mercury\n+\n".len() - prefix.len();
        let text = prefix + &"🍓".repeat(spare / 4) + &"x".repeat(spare % 4);
        assert!(text.chars().count() <= MAX_CHARS);
        entries.push(text);
    }
    let exact = encode(&entries);
    assert_eq!(exact.len(), 2 * 1024 * 1024);
    entries.push("one record too many".to_owned());
    assert_eq!(encode(&entries), exact);
}

#[test]
fn input_limits_accept_full_width_unicode_and_only_safe_spacing() {
    let full = "🍓".repeat(2_000);
    assert!(eligible(&full));
    assert!(!eligible(&format!("{full}x")));
    assert!(!eligible(&"x".repeat(2_001)));
    assert!(eligible("one\ttwo\nthree"));
    for text in ["", " \t\n", "a\0b", "x\u{1b}y", "one\rtwo"] {
        assert!(!eligible(text), "unexpected entry {text:?}");
    }
}

#[cfg(unix)]
#[test]
fn directories_are_refused_and_only_mode_0600_skips_chmod() -> Result<()> {
    let dir = tempdir()?;
    assert!(open(dir.path(), false).is_err());
    assert!(has_private_mode(0o100600));
    for mode in [0o100400, 0o100640, 0o100604, 0o101600, 0o102600, 0o104600] {
        assert!(!has_private_mode(mode), "{mode:o}");
    }
    Ok(())
}

#[test]
fn a_complete_entry_at_the_start_of_the_read_window_is_kept() -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    set_enabled(root, true)?;
    // The tail starts at the newline before the first complete record.
    // Fill the final comment to the boundary without creating a giant prompt.
    let mut data = b"+partial\n# date\n+kept\n#".to_vec();
    data.resize(b"+partial".len() + MAX_BYTES, b'-');
    fs::write(root.join(HISTORY), data)?;
    assert_eq!(list(root)?, ["kept"]);
    fs::write(root.join(HISTORY), vec![b'x'; MAX_BYTES + 1])?;
    assert!(list(root)?.is_empty());
    Ok(())
}
