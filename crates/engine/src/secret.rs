//! Credentials at rest. Saved API keys and sign-in tokens are encrypted with a key kept in the
//! system's credential store: the macOS Keychain, Windows Credential Manager or the Linux Secret
//! Service. Where there is none (a headless Linux host, say) they stay in files only the user's
//! account can read, as before.
//!
//! Only the app's own data directory uses the credential store. Another directory may be a copy, a
//! test or a different machine's data.
use anyhow::{Context, Result, anyhow, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use fs2::FileExt;
use ring::{
    aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey},
    rand::{SecureRandom, SystemRandom},
};
use std::{path::Path, sync::OnceLock, time::Duration};

const MARK: &str = "mercury-sealed:1:";
const LEGACY_MARK: &str = "hermes-sealed:1:";
const SERVICE: &str = "io.github.itsflownium.mercury";
const LEGACY_SERVICE: &str = "Hermes Rust Desktop";
const ACCOUNT: &str = "storage-key";
/// The system may ask the user to allow access.
const ASK: Duration = Duration::from_secs(30);

type Key = [u8; 32];

fn own_directory(dir: &Path) -> bool {
    #[cfg(test)]
    if dir.join(".sealed-in-tests").exists() {
        return true;
    }
    // The gateway and named profile windows set MERCURY_DATA_DIR to select
    // a profile. Credential eligibility depends on where that profile lives.
    let Ok(base) = crate::history::Store::application_dir() else { return false };
    let resolve = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_owned());
    let dir = resolve(dir);
    dir.starts_with(resolve(&base)) || crate::history::Store::legacy_application_dir()
        .is_ok_and(|legacy| dir.starts_with(resolve(&legacy)))
}

/// The storage key, created on first use. Asked for once per process.
fn key() -> Option<&'static Key> {
    static KEY: OnceLock<Option<Key>> = OnceLock::new();
    cached_key(&KEY, || {
        load_or_create(&crate::history::Store::application_dir()?, &entry(SERVICE, ACCOUNT)?, || {
            entry(LEGACY_SERVICE, ACCOUNT)
        })
    })
}

fn legacy_key() -> Option<&'static Key> {
    static LEGACY: OnceLock<Option<Key>> = OnceLock::new();
    cached_key(&LEGACY, || {
        entry(LEGACY_SERVICE, ACCOUNT)?.get_secret()?.try_into()
            .map_err(|_| anyhow!("The legacy storage key is not valid"))
    })
}

fn cached_key(cache: &'static OnceLock<Option<Key>>, load: fn() -> Result<Key>) -> Option<&'static Key> {
    if cfg!(test) {
        return Some(&[7; 32]); // Tests leave the system's credential store alone.
    }
    cache.get_or_init(|| {
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = send.send(load());
        });
        match receive.recv_timeout(ASK) {
            Ok(Ok(key)) => Some(key),
            Ok(Err(error)) => {
                eprintln!("The system credential store is unavailable: {error:#}");
                None
            }
            Err(_) => {
                eprintln!("The system credential store did not answer");
                None
            }
        }
    }).as_ref()
}

/// Linux: the Secret Service by name. The kernel keyring, which other crates may make the default,
/// does not outlive a restart.
fn entry(service: &str, account: &str) -> Result<keyring::Entry> {
    #[cfg(target_os = "linux")]
    return Ok(keyring::Entry::new_with_credential(Box::new(
        keyring::secret_service::SsCredential::new_with_target(None, service, account)?,
    )));
    #[cfg(not(target_os = "linux"))]
    Ok(keyring::Entry::new(service, account)?)
}

fn load_or_create(base: &Path, current: &keyring::Entry, legacy: impl FnOnce() -> Result<keyring::Entry>) -> Result<Key> {
    // An explicit legacy profile must not initialize a second native root.
    let parent = base.parent().context("Missing application data parent")?;
    std::fs::create_dir_all(parent)?;
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(parent.join(".mercury-storage-key.lock"))?;
    lock.lock_exclusive()?;
    match current.get_secret() {
        Ok(saved) => saved.try_into().map_err(|_| anyhow!("The saved storage key is not valid")),
        Err(keyring::Error::NoEntry) => {
            // Never replace an unreadable key. Old encrypted values still use it.
            let key: Key = match legacy()?.get_secret() {
                Ok(saved) => saved.try_into().map_err(|_| anyhow!("The legacy storage key is not valid"))?,
                Err(keyring::Error::NoEntry) => {
                    let mut key = Key::default();
                    SystemRandom::new().fill(&mut key).map_err(|_| anyhow!("The system random source failed"))?;
                    key
                }
                Err(error) => return Err(error.into()),
            };
            current.set_secret(&key)?;
            ensure!(current.get_secret()? == key, "The credential store did not keep the storage key");
            Ok(key)
        }
        Err(error) => Err(error.into()),
    }
}

/// Where a profile's saved credentials are kept, and why.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "storage", rename_all = "snake_case")]
pub enum StoragePolicy {
    /// Encrypted with a key held in the system's credential store.
    SystemStore,
    /// In files only the user's account can read. `reason` says why and how to change it.
    OwnerOnlyFiles { reason: &'static str },
}

/// How credentials saved in `dir` are stored. For the app's own data this asks for the storage
/// key, which the system may take a moment to answer, once per process.
pub fn policy(dir: &Path) -> StoragePolicy {
    if !own_directory(dir) {
        return StoragePolicy::OwnerOnlyFiles {
            reason: "This profile is outside the app's data folder, so the system credential store is not used for it",
        };
    }
    match key() {
        Some(_) => StoragePolicy::SystemStore,
        None => StoragePolicy::OwnerOnlyFiles {
            reason: "The system credential store is locked or unavailable. Unlock it, or start a Secret Service on a headless Linux host, then restart the gateway; credentials saved meanwhile stay in owner-only files",
        },
    }
}

/// Ask for the storage key now if `dir` uses it. The system may wait for the user, and nobody else
/// should have to wait for a lock held meanwhile.
pub fn prepare(dir: &Path) {
    if own_directory(dir) {
        key();
    }
}

/// Encrypt text that will be stored in `dir`, where that is possible.
pub fn seal(dir: &Path, text: &str) -> Result<String> {
    if text.is_empty() || !own_directory(dir) {
        return Ok(text.to_owned());
    }
    match key() {
        Some(key) => seal_with(key, text),
        None => Ok(text.to_owned()),
    }
}

/// Whether this value is stored encrypted.
pub fn is_sealed(text: &str) -> bool {
    text.starts_with(MARK) || text.starts_with(LEGACY_MARK)
}

pub fn unseal(text: &str) -> Result<String> {
    if !is_sealed(text) {
        return Ok(text.to_owned());
    }
    let key = key().context("The system credential store is locked or unavailable, so the saved credential could not be read")?;
    unseal_saved(key, text, legacy_key)
}

// A restored legacy profile can predate a separately initialized Mercury key.
// Only its authenticated legacy envelope may use the original account's key.
fn unseal_saved<'a>(key: &Key, text: &str, legacy: impl FnOnce() -> Option<&'a Key>) -> Result<String> {
    match unseal_with(key, text) {
        Err(error) if text.starts_with(LEGACY_MARK) => {
            let Some(previous) = legacy().filter(|previous| *previous != key) else { return Err(error) };
            unseal_with(previous, text)
        }
        result => result,
    }
}

fn seal_with(key: &Key, text: &str) -> Result<String> {
    seal_as(key, text, MARK)
}

fn seal_as(key: &Key, text: &str, mark: &str) -> Result<String> {
    let cipher = LessSafeKey::new(UnboundKey::new(&AES_256_GCM, key).map_err(|_| anyhow!("Invalid storage key"))?);
    let mut nonce = [0; NONCE_LEN];
    SystemRandom::new().fill(&mut nonce).map_err(|_| anyhow!("The system random source failed"))?;
    let mut data = text.as_bytes().to_vec();
    cipher.seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::from(mark), &mut data)
        .map_err(|_| anyhow!("Could not encrypt the credential"))?;
    let mut out = nonce.to_vec();
    out.append(&mut data);
    Ok(format!("{mark}{}", STANDARD.encode(out)))
}

fn unseal_with(key: &Key, text: &str) -> Result<String> {
    let mark = if text.starts_with(LEGACY_MARK) { LEGACY_MARK } else { MARK };
    let mut data = STANDARD.decode(text.strip_prefix(mark).context("Not an encrypted credential")?)
        .context("The saved credential is damaged")?;
    ensure!(data.len() > NONCE_LEN, "The saved credential is damaged");
    let mut sealed = data.split_off(NONCE_LEN);
    let cipher = LessSafeKey::new(UnboundKey::new(&AES_256_GCM, key).map_err(|_| anyhow!("Invalid storage key"))?);
    let nonce = Nonce::try_assume_unique_for_key(&data).map_err(|_| anyhow!("The saved credential is damaged"))?;
    let plain = cipher.open_in_place(nonce, Aad::from(mark), &mut sealed)
        .map_err(|_| anyhow!("The saved credential was encrypted with a different key. Enter it again"))?;
    Ok(String::from_utf8(plain.to_vec())?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sealed_text_needs_its_key_and_is_not_readable() {
        let sealed = seal_with(&[7; 32], "sk-fixture-value").unwrap();
        assert!(is_sealed(&sealed) && !sealed.contains("fixture"));
        assert_ne!(sealed, seal_with(&[7; 32], "sk-fixture-value").unwrap());
        assert_eq!(unseal_with(&[7; 32], &sealed).unwrap(), "sk-fixture-value");
        assert_eq!(unseal(&sealed).unwrap(), "sk-fixture-value");
        assert!(unseal_with(&[8; 32], &sealed).is_err());
        assert!(sealed.starts_with(MARK));
        let legacy = seal_as(&[7; 32], "previous", LEGACY_MARK).unwrap();
        assert!(is_sealed(&legacy));
        assert_eq!(unseal_with(&[7; 32], &legacy).unwrap(), "previous");
        assert!(unseal_with(&[7; 32], &legacy.replace(LEGACY_MARK, MARK)).is_err());
        assert!(unseal_with(&[7; 32], "mercury-sealed:1:AAAA").is_err());
        assert_eq!(unseal("plain from an earlier version").unwrap(), "plain from an earlier version");
    }

    #[test]
    fn adopts_only_a_valid_legacy_key_when_the_current_entry_is_missing() -> Result<()> {
        let mock = || keyring::Entry::new_with_credential(Box::new(keyring::mock::MockCredential::default()));
        let dir = tempfile::tempdir()?;
        let base = dir.path().join("new");
        let current = mock();
        let invalid = mock();
        let key = ring::rand::generate::<Key>(&SystemRandom::new()).unwrap().expose();
        invalid.set_secret(&key[..12])?;
        assert!(load_or_create(&base, &current, || Ok(invalid)).is_err());
        assert!(matches!(current.get_secret(), Err(keyring::Error::NoEntry)));
        let previous = mock();
        previous.set_secret(&key)?;
        assert!(load_or_create(&base, &current, || Ok(previous))? == key);
        assert!(current.get_secret()? == key);
        assert!(load_or_create(&base, &current, || panic!("unexpected fallback"))? == key);
        assert!(!base.exists());
        Ok(())
    }

    #[test]
    fn restored_legacy_secrets_can_use_a_distinct_original_key() {
        let original = [1; 32];
        let current = [2; 32];
        let restored = seal_as(&[7; 32], "older account", LEGACY_MARK).unwrap();
        assert_eq!(unseal_saved(&current, &restored, legacy_key).unwrap(), "older account");
        let saved = seal_as(&original, "legacy", LEGACY_MARK).unwrap();
        assert_eq!(unseal_saved(&current, &saved, || Some(&original)).unwrap(), "legacy");
        assert!(unseal_saved(&current, &saved, || None).is_err());
        assert_eq!(unseal_saved(&original, &saved, || panic!("unnecessary fallback")).unwrap(), "legacy");
        let modern = seal_with(&original, "modern").unwrap();
        assert!(unseal_saved(&current, &modern, || panic!("wrong namespace")).is_err());
    }

    #[test]
    fn other_directories_do_not_use_the_credential_store() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(seal(dir.path(), "value").unwrap(), "value");
        assert!(matches!(policy(dir.path()), StoragePolicy::OwnerOnlyFiles { reason } if reason.contains("outside the app's data folder")));
        std::fs::write(dir.path().join(".sealed-in-tests"), "").unwrap();
        assert_eq!(policy(dir.path()), StoragePolicy::SystemStore);
    }

    #[test]
    fn data_directory_override_does_not_disable_application_encryption() {
        const CHILD: &str = "MERCURY_CREDENTIAL_POLICY_TEST_CHILD";
        let app_dir = crate::history::Store::application_dir().unwrap();
        if std::env::var_os(CHILD).is_some() {
            assert_eq!(crate::Session::default_dir().unwrap(), app_dir);
            let sealed = seal(&app_dir, "test credential").unwrap();
            assert!(is_sealed(&sealed));
            assert_eq!(unseal(&sealed).unwrap(), "test credential");
            return;
        }

        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "secret::tests::data_directory_override_does_not_disable_application_encryption",
            ])
            .env("MERCURY_DATA_DIR", &app_dir)
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            child.status.success(),
            "{}{}",
            String::from_utf8_lossy(&child.stdout),
            String::from_utf8_lossy(&child.stderr),
        );
    }

    /// Uses the real credential store: `cargo test -- --ignored the_system_store`
    #[test]
    #[ignore = "writes an entry to the system credential store"]
    fn the_system_store_keeps_a_secret() {
        let entry = entry("Mercury test", "storage-key-test").unwrap();
        let key = ring::rand::generate::<Key>(&SystemRandom::new()).unwrap().expose();
        entry.set_secret(&key).unwrap();
        let saved = entry.get_secret();
        entry.delete_credential().unwrap();
        assert!(saved.unwrap() == key);
    }
}
