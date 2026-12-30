//! Credential brokerage for browser logins: saved logins for one profile, filled into a page by
//! the optional browser integration without ever becoming model-visible.
//!
//! Logins live in `<profile>/vault-fill.json` under a lock file; the password and an optional
//! authenticator seed are sealed with the profile credential store like every other credential this profile
//! saves. A login is bound to one origin (`https://host[:port]`): a fill for another origin is
//! refused, and so is a fill while the machine's vault-use permission is not granted (the caller
//! admits that through the machine permission broker first).
//!
//! What leaves this module is either the in-memory [`Fill`], which the browser driver types into
//! the page, or its [`Fill::summary`], which carries counts and the origin alone. The password and
//! any one-time code are also masked by [`Fill::redact`] for every string the integration returns.
use anyhow::{Context, Result, bail, ensure};
#[cfg(test)]
use tests::credential_fixture::{seal_value, unseal_value};
#[cfg(not(test))]
use mercury_engine::secret::{seal as seal_value, unseal as unseal_value};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, io::Write, path::Path};

const STORE: &str = "vault-fill.json";
const LOCK: &str = "vault-fill.lock";
/// How long one time-based code is valid, in seconds.
const TOTP_STEP: i64 = 30;
/// The number of digits a one-time code has.
const TOTP_DIGITS: u32 = 6;

/// One saved login, as stored: the password and authenticator seed are sealed.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Login {
    origin: String,
    identifier: String,
    sealed_secret: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sealed_otp: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct State {
    #[serde(default)]
    logins: BTreeMap<String, Login>,
}

/// A login resolved for one page: the values the driver types, never a tool result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fill {
    origin: String,
    identifier: String,
    secret: String,
    otp: Option<String>,
}

impl Fill {
    pub fn origin(&self) -> &str { &self.origin }
    pub fn identifier(&self) -> &str { &self.identifier }
    pub fn secret(&self) -> &str { &self.secret }
    pub fn otp(&self) -> Option<&str> { self.otp.as_deref() }

    /// How many fields a fill writes: the identifier and the password, plus the code when the
    /// login holds an authenticator seed.
    pub fn fields(&self) -> usize {
        2 + usize::from(self.otp.is_some())
    }

    /// The model-visible result of a fill: where it filled and how many fields, never a value.
    pub fn summary(&self) -> serde_json::Value {
        serde_json::json!({
            "origin": self.origin,
            "filled_fields": self.fields(),
            "identifier_filled": true,
            "otp_filled": self.otp.is_some(),
        })
    }

    /// The exact strings that must never leave the integration: the password, its
    /// percent-encoded form (a page URL or error can carry either) and the one-time code.
    pub fn masks(&self) -> Vec<String> {
        let mut forms = vec![self.secret.clone()];
        let encoded = percent_encode(&self.secret);
        if encoded != self.secret {
            forms.push(encoded);
        }
        if let Some(otp) = &self.otp {
            forms.push(otp.clone());
        }
        forms
    }

    /// Masks the password and the one-time code in any text the integration returns.
    pub fn redact(&self, text: &str) -> String {
        mask(&self.masks(), text)
    }
}

/// Replaces every one of `forms` in `text` with `[redacted]`.
pub fn mask(forms: &[String], text: &str) -> String {
    forms.iter().fold(text.to_owned(), |masked, form| masked.replace(form.as_str(), REDACTED))
}

const REDACTED: &str = "[redacted]";

fn store(profile: &Path) -> std::path::PathBuf {
    profile.join(STORE)
}

fn lock(profile: &Path) -> Result<std::fs::File> {
    let file = std::fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(profile.join(LOCK))?;
    fs2::FileExt::lock_exclusive(&file)?;
    Ok(file)
}

fn read(path: &Path) -> Result<State> {
    match std::fs::read(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
        Err(error) => Err(error).context("The saved logins could not be read"),
        Ok(bytes) => serde_json::from_slice(&bytes).context("The saved logins file is corrupt"),
    }
}

fn retry_replace(kind: std::io::ErrorKind, windows: bool) -> bool {
    windows && kind == std::io::ErrorKind::PermissionDenied
}

fn write(path: &Path, state: &State) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(path.parent().context("login store has a folder")?)?;
    file.write_all(&serde_json::to_vec(state)?)?;
    for _ in 0..40 {
        match file.persist(path) {
            Ok(_) => return Ok(()),
            Err(error) => {
                if !retry_replace(error.error.kind(), cfg!(windows)) {
                    return Err(error.error.into());
                }
                file = error.file;
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
        }
    }
    bail!("The saved logins file stayed locked")
}

/// The one origin a login is bound to: `scheme://host[:port]`, lowercase, without a path, query,
/// fragment or credentials. Only http and https are accepted, because a fill never targets a
/// local scheme.
pub fn normalize_origin(input: &str) -> Result<String> {
    let trimmed = input.trim();
    let lowered = trimmed.to_ascii_lowercase();
    let rest = lowered.strip_prefix("https://").map(|host| ("https://", host))
        .or_else(|| lowered.strip_prefix("http://").map(|host| ("http://", host)));
    let Some((scheme, host_and_more)) = rest else {
        bail!("A login origin must be an http or https address");
    };
    let authority = host_and_more.split(['/', '?', '#']).next().unwrap_or_default();
    ensure!(!authority.is_empty(), "A login origin needs a host");
    ensure!(!authority.contains('@'), "A login origin has no credentials");
    ensure!(!authority.contains(char::is_whitespace), "A login origin has no spaces");
    Ok(format!("{scheme}{authority}"))
}

/// Save one profile's login for `origin`, replacing an earlier login for the same origin. The
/// password and optional authenticator seed (a base32 setup key) are sealed before they are
/// written. Returns the normalized origin the login is bound to.
pub fn save_login(profile: &Path, origin: &str, identifier: &str, secret: &str, otp_seed: Option<&str>) -> Result<String> {
    let origin = normalize_origin(origin)?;
    ensure!(!identifier.trim().is_empty(), "A login needs an identifier");
    ensure!(!secret.is_empty(), "A login needs a password");
    let otp_seed = otp_seed.filter(|seed| !seed.trim().is_empty());
    if let Some(seed) = otp_seed {
        // Refuse a seed that could never produce a code, before it is saved.
        totp(seed, 0)?;
    }
    // The general credential policy can fall back to owner-only plaintext files.
    // Browser logins require sealed storage even in external profiles.
    let seal = |value: &str| -> Result<String> {
        let sealed = seal_value(profile, value)?;
        ensure!(sealed != value, "A browser login needs the system credential store");
        Ok(sealed)
    };
    let sealed_secret = seal(secret)?;
    let sealed_otp = match otp_seed {
        Some(seed) => Some(seal(seed)?),
        None => None,
    };
    let _lock = lock(profile)?;
    let path = store(profile);
    let mut state = read(&path)?;
    state.logins.insert(origin.clone(), Login {
        origin: origin.clone(),
        identifier: identifier.trim().to_owned(),
        sealed_secret,
        sealed_otp,
    });
    write(&path, &state)?;
    Ok(origin)
}

/// Forget the login bound to `origin`. Returns whether there was one.
pub fn remove_login(profile: &Path, origin: &str) -> Result<bool> {
    let origin = normalize_origin(origin)?;
    let _lock = lock(profile)?;
    let path = store(profile);
    let mut state = read(&path)?;
    let removed = state.logins.remove(&origin).is_some();
    if removed {
        write(&path, &state)?;
    }
    Ok(removed)
}

/// The origins this profile has a login for, without any value.
pub fn origins(profile: &Path) -> Result<Vec<String>> {
    Ok(read(&store(profile))?.logins.into_keys().collect())
}

/// Resolve the login for `origin` into the values a driver fills at `now` (Unix seconds). The
/// origin must match the saved one exactly; a login never fills another site.
pub fn fill(profile: &Path, origin: &str, now: i64) -> Result<Fill> {
    let origin = normalize_origin(origin)?;
    let login = read(&store(profile))?.logins.remove(&origin)
        .with_context(|| format!("No saved login for {origin}"))?;
    let secret = unseal_value(&login.sealed_secret)?;
    let otp = match &login.sealed_otp {
        Some(sealed) => Some(totp(&unseal_value(sealed)?, now)?),
        None => None,
    };
    Ok(Fill { origin: login.origin, identifier: login.identifier, secret, otp })
}

/// The six-digit time-based code for a base32 authenticator seed at `now` (RFC 6238, SHA-1,
/// 30-second steps, RFC 4648 base32 with padding optional).
pub fn totp(seed: &str, now: i64) -> Result<String> {
    let key = base32_decode(seed)?;
    ensure!(!key.is_empty(), "An authenticator seed is empty");
    let counter = (now.div_euclid(TOTP_STEP)).max(0) as u64;
    let signing = ring::hmac::Key::new(ring::hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, &key);
    let tag = ring::hmac::sign(&signing, &counter.to_be_bytes());
    let digest = tag.as_ref();
    let offset = usize::from(digest[digest.len() - 1] & 0x0f);
    let code = u32::from_be_bytes([digest[offset] & 0x7f, digest[offset + 1], digest[offset + 2], digest[offset + 3]]);
    Ok(format!("{:0width$}", code % 10u32.pow(TOTP_DIGITS), width = TOTP_DIGITS as usize))
}

/// Decodes RFC 4648 base32, ignoring spaces, dashes and padding.
fn base32_decode(seed: &str) -> Result<Vec<u8>> {
    let mut buffer: u32 = 0;
    let mut bits: u32 = 0;
    let mut out = Vec::new();
    for character in seed.chars() {
        if matches!(character, ' ' | '-' | '=') {
            continue;
        }
        let value = match character.to_ascii_uppercase() {
            c @ 'A'..='Z' => c as u32 - 'A' as u32,
            c @ '2'..='7' => c as u32 - '2' as u32 + 26,
            other => bail!("The authenticator seed has an invalid character: {other:?}"),
        };
        buffer = (buffer << 5) + value;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    Ok(out)
}

/// Percent-encodes everything outside RFC 3986's unreserved set.
fn percent_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(byte as char),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests;
