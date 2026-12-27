//! Bounded HTTP for the two web tools. A configured endpoint (the profile's search
//! instance) may be local; a model-supplied link is resolved, refused when any
//! address is private, and connected to the checked addresses with redirects
//! reported rather than followed.

use anyhow::{Context as _, Result, ensure};
use serde_json::Value;
use std::{future::Future, net::SocketAddr, pin::Pin, time::Duration};

/// The largest provider reply a media tool reads.
pub(crate) const MAX_REPLY_BYTES: usize = 4 * 1024 * 1024;

/// One HTTP reply reduced to what a web tool reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Reply {
    pub status: u16,
    pub content_type: String,
    pub body: Vec<u8>,
}

impl Reply {
    pub(crate) fn succeeded(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub(crate) fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub(crate) fn json(self) -> Result<Value> {
        serde_json::from_slice(&self.body).context("The provider did not answer JSON")
    }
}

/// Whether a request may leave for a model-supplied address or a configured one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Scope {
    /// A configured endpoint: the profile's search instance.
    Configured,
    /// An address the model chose: every resolved address must be public.
    Public,
}

pub(crate) type Pending<'a> = Pin<Box<dyn Future<Output = Result<Reply>> + Send + 'a>>;

/// The web transport seam. A test replaces it with a deterministic source; the
/// production client talks to the network with bounded reads.
pub(crate) trait Transport: Send + Sync {
    fn get<'a>(&'a self, url: String, scope: Scope, headers: Vec<(String, String)>) -> Pending<'a>;
}

/// The production transport: one bounded request, no retries, no proxy.
pub(crate) struct Http;

impl Http {
    fn client(addresses: Option<(&str, &[SocketAddr])>) -> Result<reqwest::Client> {
        let mut builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .user_agent(concat!("Mercury/", env!("CARGO_PKG_VERSION")));
        if let Some((host, addresses)) = addresses {
            builder = builder.resolve_to_addrs(host, addresses);
        }
        builder.build().context("Could not start the web request")
    }
}

async fn read(response: reqwest::Result<reqwest::Response>, limit: usize) -> Result<Reply> {
    let mut response = response.context("request failed")?;
    let status = response.status().as_u16();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.context("request failed")? {
        ensure!(
            chunk.len() <= limit.saturating_sub(body.len()),
            "the reply exceeds {limit} bytes"
        );
        body.extend_from_slice(&chunk);
    }
    Ok(Reply { status, content_type, body })
}

impl Transport for Http {
    fn get<'a>(&'a self, url: String, scope: Scope, headers: Vec<(String, String)>) -> Pending<'a> {
        Box::pin(async move {
            let url = reqwest::Url::parse(&url).context("invalid URL")?;
            let request = match scope {
                Scope::Configured => {
                    ensure!(
                        matches!(url.scheme(), "http" | "https") && url.username().is_empty() && url.password().is_none(),
                        "the configured URL must be plain http(s)"
                    );
                    let client = Self::client(None)?;
                    let mut request = client.get(url);
                    for (name, value) in &headers {
                        request = request.header(name, value);
                    }
                    request.send().await
                }
                Scope::Public => {
                    let (host, addresses) = crate::references::public_addresses(&url)
                        .await
                        .map_err(anyhow::Error::msg)?;
                    let client = Self::client(Some((&host, &addresses)))?;
                    let mut request = client.get(url);
                    for (name, value) in &headers {
                        request = request.header(name, value);
                    }
                    request.send().await
                }
            };
            read(request, MAX_REPLY_BYTES).await
        })
    }
}

/// Reject any reply that is not readable HTML or text.
pub(crate) fn readable(reply: &Reply) -> Result<()> {
    let mime = reply
        .content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    ensure!(
        mime.is_empty() || mime.contains("html") || mime.starts_with("text/"),
        "web_extract reads HTML and text pages, not {mime}"
    );
    Ok(())
}
