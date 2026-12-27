//! What a ChatGPT plan has left, as the Codex backend reports it. This is the plan's own limit. It
//! says nothing about the context window or the tokens a chat used.
use super::{client, for_base_url, identity, request_credential};
use crate::provider::{Provider, RequestCredential, codex_account_headers, failed_status};
use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;

const ACCOUNT: &str = "openai-codex";
const USAGE: &str = "https://chatgpt.com/backend-api/wham/usage";
const MAX_REPLY: usize = 64 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub struct Allowance {
    pub plan: Option<String>,
    pub windows: Vec<Window>,
    /// The backend refuses requests until a limit resets.
    pub limited: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Window {
    /// How long the window lasts.
    pub minutes: Option<u64>,
    /// Percent used, 0 to 100.
    pub used: f64,
    /// Unix seconds.
    pub resets_at: Option<i64>,
}

impl Allowance {
    /// Latest reset across full windows, if there is at least one and all report a time.
    pub fn resets_at(&self) -> Option<i64> {
        let mut full = self.windows.iter().filter(|window| window.used >= 100.0);
        let first = full.next()?.resets_at?;
        full.try_fold(first, |latest, window| Some(latest.max(window.resets_at?)))
    }
}

/// An allowance and the sign-in it belongs to.
#[derive(Clone, Debug, PartialEq)]
pub struct Reading {
    pub account: String,
    pub allowance: Allowance,
}

/// A refusal during inference. A fresh nonce lets Desktop match the sign-in locally
/// without putting its token, grant or a stable account identifier in a session event.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct TurnLimit {
    nonce: String,
    tag: [u8; 32],
}

impl TurnLimit {
    pub fn new(account: &str) -> Self {
        let nonce = crate::provider::new_grant_identity();
        let tag = crate::provider::digest(&[&nonce, account]);
        Self { nonce, tag }
    }

    pub fn matches(&self, account: &str) -> bool {
        self.tag == crate::provider::digest(&[&self.nonce, account])
    }
}

/// Whether requests to `base_url` use the saved ChatGPT sign-in. A typed key or another endpoint has
/// no plan.
pub fn applies(base_url: &str, api_key: &str) -> bool {
    api_key.trim().is_empty()
        && for_base_url(base_url).is_some_and(|account| account.id == ACCOUNT)
}

/// The ChatGPT sign-in in use now, for matching a [`Reading`] to it.
pub fn account() -> Option<String> {
    identity(ACCOUNT)
}

/// Ask the backend once. This never runs inference, spends a credit or changes the sign-in used.
pub async fn read() -> Result<Reading> {
    read_from(USAGE, request_credential(ACCOUNT).await?).await
}

async fn read_from(url: &str, mut credential: RequestCredential) -> Result<Reading> {
    let client = client(ACCOUNT)?;
    let account = credential.identity();
    let request = |key: &str| {
        let request = client.get(url).bearer_auth(key).header("accept", "application/json");
        codex_account_headers(key)
            .into_iter()
            .fold(request, |request, (name, value)| request.header(name, value))
    };
    let mut response = match Provider::renewing_request(&mut credential, request).await {
        Ok(response) => response,
        Err(error) => match failed_status(&error) {
            Some(status) => bail!("The plan allowance check returned HTTP {status}"),
            None => bail!("The plan allowance check could not reach ChatGPT"),
        },
    };
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok().context("The plan allowance check was interrupted")? {
        ensure!(body.len() + chunk.len() <= MAX_REPLY, "The plan allowance reply was too large");
        body.extend_from_slice(&chunk);
    }
    let reply = serde_json::from_slice(&body).ok().context("ChatGPT returned an invalid plan allowance")?;
    Ok(Reading { account, allowance: allowance(&reply)? })
}

/// A reply that reports no limit at all is unknown. It never means nothing is used or nothing is left.
fn allowance(reply: &Value) -> Result<Allowance> {
    let limits = &reply["rate_limit"];
    let windows: Vec<_> = ["primary_window", "secondary_window"]
        .iter()
        .filter_map(|name| window(&limits[name]))
        .collect();
    let refused = limits["allowed"].as_bool().map(|allowed| !allowed);
    let reached = limits["limit_reached"].as_bool();
    let limited = match (refused, reached) {
        (None, None) => windows.iter().any(|window| window.used >= 100.0),
        flags => flags.0 == Some(true) || flags.1 == Some(true),
    };
    ensure!(limited || !windows.is_empty(), "ChatGPT did not report a plan allowance");
    Ok(Allowance { plan: plan(&reply["plan_type"]), windows, limited })
}

fn window(value: &Value) -> Option<Window> {
    let used = value["used_percent"].as_f64().filter(|used| *used >= 0.0)?;
    Some(Window {
        minutes: value["limit_window_seconds"].as_u64().map(|seconds| seconds / 60).filter(|minutes| *minutes > 0),
        used: used.min(100.0),
        resets_at: value["reset_at"].as_i64().filter(|at| *at > 0 && chrono::DateTime::from_timestamp(*at, 0).is_some()),
    })
}

/// A plan name is shown as given, so accept only a short plain word.
fn plan(value: &Value) -> Option<String> {
    let name = value.as_str()?;
    let plain = (1..=32).contains(&name.len())
        && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
    plain.then(|| name.replace('_', " "))
}

#[cfg(test)]
mod tests;
