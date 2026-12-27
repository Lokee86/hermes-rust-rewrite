//! A detached snapshot of one resolved provider route for a web or media tool request.
//!
//! The request reuses the route's own HTTP client (TLS and dialing policy), wire authentication,
//! managed sign-in renewal, credential redaction and reply bounds. It never reconstructs a
//! provider from defaults and never falls back to another account or endpoint.
use super::{ActiveKeys, Config, Provider, Protocol, RequestCredential};
use crate::media_tools::Reply;
use anyhow::{Context as _, Result, anyhow, ensure};
use reqwest::Url;
use serde_json::Value;
use std::sync::PoisonError;
use std::time::Duration;

const MEDIA_TIMEOUT: Duration = Duration::from_secs(120);
const ERROR_BYTES: usize = 65_536;

/// The route snapshot a media tool calls after its route was captured. Cloning shares the same
/// resolved endpoint and credential source.
pub(crate) struct MediaClient(Provider);

impl MediaClient {
    pub(crate) fn new(provider: &Provider) -> Self {
        let keys = provider.keys.lock().unwrap_or_else(PoisonError::into_inner);
        let current = keys
            .current
            .clone()
            .unwrap_or_else(|| provider.config.api_key.clone());
        let grant = keys.grant.clone();
        drop(keys);
        Self(Provider {
            client: provider.client.clone(),
            config: provider.config.clone(),
            compaction: Default::default(),
            protocol: provider.protocol,
            endpoint: provider.endpoint.clone(),
            options: provider.options.clone(),
            renew: provider.renew.clone(),
            keys: std::sync::Mutex::new(ActiveKeys {
                current: Some(current),
                grant,
                previous: Vec::new(),
            }),
            unresolved: provider.unresolved.clone(),
            cliproxyapi_route: provider.cliproxyapi_route.clone(),
            fallback_credentials: None,
            fallback_lacks_pdf: false,
            pool_member: None,
            clock: provider.clock.clone(),
        })
    }

    pub(crate) fn endpoint(&self) -> &Url {
        &self.0.endpoint
    }

    pub(crate) fn protocol(&self) -> Protocol {
        self.0.protocol
    }

    pub(crate) fn config(&self) -> &Config {
        &self.0.config
    }

    /// The API root this route's sibling endpoints (`/audio/speech`) hang off: the resolved model
    /// endpoint with its wire suffix trimmed once, so an already complete endpoint never gains a
    /// second suffix.
    fn api_root(&self) -> Option<&str> {
        self.0
            .endpoint
            .as_str()
            .trim_end_matches('/')
            .strip_suffix(self.0.protocol.path())
            .map(|root| root.trim_end_matches('/'))
            .filter(|root| !root.is_empty())
    }

    /// One request to this route's model endpoint (`leaf == None`) or a sibling endpoint below its
    /// API root. The reply body is bounded as it streams; an oversized reply is refused instead of
    /// buffered.
    pub(crate) async fn exchange(
        &self,
        leaf: Option<&str>,
        body: &Value,
        accept: &str,
        limit: usize,
    ) -> Result<Reply> {
        let endpoint = match leaf {
            None => self.0.endpoint.clone(),
            Some(leaf) => {
                let root = self.api_root().context("The selected route has no API root")?;
                Url::parse(&format!("{root}/"))
                    .and_then(|base| base.join(leaf))
                    .context("The selected route cannot reach a sibling endpoint")?
            }
        };
        let credential = match &self.0.renew {
            Some(renew) => renew().await.map_err(|error| {
                anyhow!(
                    "The provider sign-in could not be renewed: {}",
                    self.0.error_message(&format!("{error:#}"))
                )
            })?,
            None => RequestCredential::borrowed(self.0.key()),
        };
        let response = self.0.post(&endpoint, body, accept, &credential.key).timeout(MEDIA_TIMEOUT)
            .send()
            .await
            .map_err(|error| anyhow!("Could not reach the provider: {}", self.0.error_message(&format!("{error:#}"))))?;
        let status = response.status().as_u16();
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let cap = if (200..300).contains(&status) {
            limit.min(crate::media_tools::MAX_REPLY_BYTES)
        } else {
            ERROR_BYTES
        };
        let mut bytes = Vec::new();
        let mut response = response;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| anyhow!("The provider reply failed: {}", self.0.error_message(&format!("{error:#}"))))?
        {
            ensure!(
                chunk.len() <= cap.saturating_sub(bytes.len()),
                "The provider reply exceeds {cap} bytes"
            );
            bytes.extend_from_slice(&chunk);
        }
        Ok(Reply { status, content_type, body: bytes })
    }

    /// The provider's own refusal reason with credentials masked.
    pub(crate) fn error_text(&self, reply: &Reply) -> String {
        let value: Value = serde_json::from_slice(&reply.body).unwrap_or(Value::Null);
        let reason = [
            "/error/message",
            "/error/detail",
            "/error",
            "/message",
            "/detail",
        ]
        .into_iter()
        .find_map(|path| value.pointer(path).and_then(Value::as_str))
        .map(str::to_owned)
        .unwrap_or_else(|| String::from_utf8_lossy(&reply.body).chars().take(300).collect());
        self.0.error_message(&reason).chars().take(300).collect()
    }
}
