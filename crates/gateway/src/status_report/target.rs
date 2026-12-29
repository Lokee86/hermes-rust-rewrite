use reqwest::{
    Client, Url,
    header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue},
};
use std::{
    fs::{self, File, OpenOptions},
    path::Path,
    time::Duration,
};

use super::schedule::Reply;

pub(super) struct Lease {
    file: File,
    owner: u32,
}

impl Drop for Lease {
    fn drop(&mut self) {
        // A child between fork and exec may still share this open file description.
        // Only the acquiring process may release the shared lock.
        if self.owner == std::process::id() {
            let _ = self.file.unlock();
        }
    }
}

// Neither the destination nor its credential belongs in diagnostics.
pub(super) struct Target {
    url: Url,
    authorization: HeaderValue,
}

impl Target {
    pub(super) fn parse(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        let (scheme, rest) = raw.split_once("://")?;
        let authority = rest.split(['/', '?', '#']).next()?;
        if !scheme.eq_ignore_ascii_case("https")
            || authority.is_empty()
            || authority.contains('@')
            || raw.contains('\\')
            || raw.chars().any(char::is_control)
        {
            return None;
        }
        let mut url = Url::parse(raw).ok()?;
        if url.host().is_none() || url.port() == Some(0) {
            return None;
        }
        let mut routing = Vec::new();
        let mut token = None;
        for pair in url.query()?.split('&').filter(|p| !p.is_empty()) {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            if key == "t" {
                if token.is_some() {
                    return None;
                }
                // A literal plus in a bearer credential is not a form-encoded space.
                let decoded = percent_encoding::percent_decode_str(value)
                    .decode_utf8()
                    .ok()?;
                let data = decoded.trim_end_matches('=');
                if data.is_empty()
                    || !data
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-._~+/".contains(&b))
                {
                    return None;
                }
                let mut header = HeaderValue::from_str(&format!("Bearer {decoded}")).ok()?;
                header.set_sensitive(true);
                token = Some(header);
            } else {
                // An encoded duplicate must not deliver a second credential in the URL.
                if percent_encoding::percent_decode_str(key).eq(b"t".iter().copied()) {
                    return None;
                }
                routing.push(pair);
            }
        }
        let query = routing.join("&");
        url.set_query((!query.is_empty()).then_some(&query));
        url.set_fragment(None);
        Some(Self {
            url,
            authorization: token?,
        })
    }

    pub(super) fn try_lease(&self, dir: &Path) -> std::io::Result<Lease> {
        fs::create_dir_all(dir)?;
        let key = blake3::hash(self.url.as_str().as_bytes()).to_hex();
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(dir.join(key.as_str()))?;
        file.try_lock()?;
        Ok(Lease {
            file,
            owner: std::process::id(),
        })
    }

    pub(super) async fn post(&self, client: &Client, body: &[u8], limit: Duration) -> Reply {
        let result = client
            .post(self.url.clone())
            .header(AUTHORIZATION, self.authorization.clone())
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_vec())
            .timeout(limit)
            .send()
            .await;
        match result {
            Ok(response) => Reply::from_headers(response.status().as_u16(), response.headers()),
            Err(_) => Reply::Failed,
        }
    }
}

pub(super) fn client() -> reqwest::ClientBuilder {
    Client::builder()
        .https_only(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .pool_max_idle_per_host(0)
        .user_agent("mercury-gateway-status-report/1")
}

#[test]
fn dropping_the_lease_unlocks_even_with_a_duplicate_handle() {
    let dir = tempfile::tempdir().unwrap();
    let target = Target::parse("https://example.test/report?t=fixture").unwrap();
    let lease = target.try_lease(dir.path()).unwrap();
    // Model dropping an inherited copy without forking a threaded test process.
    drop(Lease {
        file: lease.file.try_clone().unwrap(),
        owner: lease.owner.wrapping_add(1),
    });
    let duplicate = lease.file.try_clone().unwrap();
    assert!(target.try_lease(dir.path()).is_err());
    drop(lease);
    let next = target.try_lease(dir.path()).unwrap();
    drop(duplicate);
    assert!(target.try_lease(dir.path()).is_err());
    drop(next);
}
