use super::{
    AcknowledgedError, Authority, MAX_BYTES, PluginAdmission, TOOL_TIMEOUT, acknowledges_effect,
    server_reply,
};
use crate::{hosted_effects, settings::ProfileSettings};
use anyhow::{Context, Result, bail, ensure};
use futures_util::StreamExt;
use reqwest::{Client, Method, RequestBuilder, Response, Url, header::ACCEPT};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::runtime::Handle;

/// Longest rejection body head reported to the caller, in characters.
const REJECTION_BODY_CHARS: usize = 300;
const REJECTION_BODY_BYTES: usize = 8 * 1024;
const REJECTION_DEADLINE: Duration = Duration::from_millis(250);

/// Only report a complete diagnostic. A partial body can end inside a credential
/// before enough of it has arrived for the redactor to recognize it.
async fn rejection_detail(mut response: Response) -> Option<String> {
    let mut raw = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if chunk.len() > REJECTION_BODY_BYTES - raw.len() {
            return None;
        }
        raw.extend_from_slice(&chunk);
    }
    let mut body = String::from_utf8_lossy(&raw)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    crate::privacy::redact(&mut body);
    if let Some((cut, _)) = body.char_indices().nth(REJECTION_BODY_CHARS) {
        body.truncate(cut);
    }
    (!body.is_empty()).then_some(body)
}

#[derive(Clone)]
pub(super) struct Http {
    client: Client,
    url: Url,
    pub(super) token: Option<String>,
    pub(super) headers: Vec<(String, String)>,
    pub(super) session: Option<String>,
    pub(super) runtime: Handle,
    callback_sensitive: Arc<AtomicBool>,
    // Prepared calls for the old session share this fence, never its replacement.
    expired: Arc<AtomicBool>,
    restarted: bool,
}

impl Http {
    pub(super) fn new(
        client: Client,
        url: Url,
        token: Option<String>,
        headers: Vec<(String, String)>,
    ) -> Self {
        Self {
            client,
            url,
            token,
            headers,
            session: None,
            runtime: Handle::current(),
            callback_sensitive: Arc::default(),
            expired: Arc::default(),
            restarted: false,
        }
    }

    pub(super) fn expired(&self) -> bool {
        self.expired.load(Ordering::Acquire)
    }

    pub(super) fn replacement(&mut self) -> Result<Self> {
        ensure!(!self.restarted, "MCP session restart already attempted");
        self.restarted = true;
        Ok(Self {
            session: None,
            expired: Arc::default(),
            ..self.clone()
        })
    }

    fn mark_status(&self, status: reqwest::StatusCode) {
        if status == reqwest::StatusCode::NOT_FOUND && self.session.is_some() {
            self.expired.store(true, Ordering::Release);
        }
    }

    #[cfg(test)]
    pub(super) fn check_status(&self, method: &str, status: reqwest::StatusCode) -> Result<()> {
        self.mark_status(status);
        ensure!(status.is_success(), "MCP {method} returned HTTP {status}");
        Ok(())
    }

    /// Reject a non-2xx reply with the server's own words: status, and the bounded head of
    /// the body (never for an SSE stream). The body is redacted before it is cut, so a
    /// credential that straddles the cut is still masked rather than half-leaked.
    pub(super) async fn check_response(
        &self,
        method: &str,
        response: Response,
    ) -> Result<Response> {
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        self.mark_status(status);
        let sse = response
            .headers()
            .get("Content-Type")
            .and_then(|header| header.to_str().ok())
            .is_some_and(|value| {
                value
                    .split(';')
                    .next()
                    .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("text/event-stream"))
            });
        if !sse
            && let Ok(Some(detail)) =
                tokio::time::timeout(REJECTION_DEADLINE, rejection_detail(response)).await
        {
            bail!("MCP {method} returned HTTP {status}: {detail}")
        }
        bail!("MCP {method} returned HTTP {status}")
    }

    pub(super) fn request(&self, method: Method, version: Option<&str>) -> RequestBuilder {
        let mut request = self
            .client
            .request(method, self.url.clone())
            .header(ACCEPT, "application/json, text/event-stream");
        if let Some(version) = version {
            request = request.header("MCP-Protocol-Version", version);
        }
        for (name, value) in &self.headers {
            request = request.header(name.as_str(), value.as_str());
        }
        if let Some(session) = &self.session {
            request = request.header("Mcp-Session-Id", session);
        }
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }
        request
    }

    pub(super) fn parallel(&self, version: &str, settings: &ProfileSettings) -> bool {
        self.session.is_some()
            && version != "2024-11-05"
            && !self.expired()
            && !self.callback_sensitive.load(Ordering::Acquire)
            && settings.allows_parallel_mcp(&self.url)
    }

    pub(super) async fn read(
        &self,
        response: Response,
        id: u32,
        version: &str,
        admission: Option<&PluginAdmission>,
        authority: Option<&Authority>,
    ) -> Result<Value> {
        let sse = response
            .headers()
            .get("Content-Type")
            .and_then(|header| header.to_str().ok())
            .is_some_and(|value| value.starts_with("text/event-stream"));
        if !sse {
            let mut data = Vec::new();
            let mut chunks = response.bytes_stream();
            while let Some(chunk) = chunks.next().await {
                let chunk = chunk?;
                ensure!(
                    data.len() + chunk.len() <= MAX_BYTES,
                    "MCP response too large"
                );
                data.extend_from_slice(&chunk);
            }
            return serde_json::from_slice(&data).context("Invalid MCP JSON response");
        }

        // Count bytes before framing so a never-terminated event cannot bypass the limit.
        let mut bytes = 0;
        let chunks = response.bytes_stream().map(move |chunk| -> Result<_> {
            let chunk = chunk?;
            bytes += chunk.len();
            ensure!(bytes <= MAX_BYTES, "MCP response too large");
            Ok(chunk)
        });
        let mut events = crate::sse::Events::new(chunks);
        while let Some(event) = events.next().await? {
            let value: Value = serde_json::from_str(&event.data)?;
            if let Some(reply) = server_reply(&value) {
                if matches!(
                    value["method"].as_str(),
                    Some("sampling/createMessage" | "elicitation/create")
                ) {
                    self.callback_sensitive.store(true, Ordering::Release);
                }
                if let Some(admission) = admission {
                    admission.check()?;
                }
                ensure!(!self.expired(), "MCP session expired");
                if let Some(authority) = authority {
                    authority.check()?;
                }
                let response = self
                    .request(Method::POST, Some(version))
                    .json(&reply)
                    .send()
                    .await?;
                let response = self.check_response("callback", response).await?;
                let _ = response;
            }
            if value["id"] == id && value.get("method").is_none() {
                return Ok(value);
            }
        }
        anyhow::bail!("MCP stream closed without response")
    }
}

pub(crate) struct ParallelCall {
    pub(super) http: Http,
    pub(super) authority: Authority,
    pub(super) admission: Option<PluginAdmission>,
    pub(super) version: String,
    pub(super) name: String,
    pub(super) id: u32,
    pub(super) method: String,
    pub(super) params: Value,
}

impl ParallelCall {
    pub(crate) async fn run(self) -> Result<Option<Value>> {
        if let Some(admission) = &self.admission {
            admission.verify_for_dispatch().await?;
        }
        if !ProfileSettings::load(&self.authority.profile).is_ok_and(|settings| {
            settings.tool_enabled(&self.name)
                && self.http.parallel(&self.version, &settings)
                && (self.authority.current)(&self.authority.profile, &settings)
        }) {
            return Ok(None);
        }
        let _effect = hosted_effects::enter()?;
        let mut pending = PendingCall {
            lease: hosted_effects::current_lease(),
            runtime: self.http.runtime.clone(),
            admission: self.admission.clone(),
            expired: self.http.expired.clone(),
            cancel: Some(self.http.request(Method::POST, Some(&self.version)).json(&json!({
                "jsonrpc":"2.0", "method":"notifications/cancelled", "params":{"requestId":self.id}
            }))),
        };
        let request = self
            .http
            .request(Method::POST, Some(&self.version))
            .json(&json!({
                "jsonrpc":"2.0", "id":self.id, "method":self.method, "params":self.params
            }));
        let result = tokio::time::timeout(TOOL_TIMEOUT, async {
            let response = request.send().await?;
            let response = self.http.check_response(&self.method, response).await?;
            let reply = self
                .http
                .read(response, self.id, &self.version, self.admission.as_ref(), Some(&self.authority))
                .await?;
            ensure!(
                reply["id"] == self.id && acknowledges_effect(&reply),
                "Missing or mismatched MCP acknowledgement"
            );
            pending.cancel = None;
            if let Some(admission) = &self.admission {
                admission.check()?;
            }
            if let Some(error) = reply.get("error") {
                return Err(AcknowledgedError(format!(
                    "MCP {} failed (code {})",
                    self.method,
                    error["code"]
                ))
                .into());
            }
            Ok(reply.get("result").cloned())
        })
        .await
        .with_context(|| format!("MCP {} timed out", self.method))?;
        result
    }
}

struct PendingCall {
    lease: Option<Arc<hosted_effects::Lease>>,
    runtime: Handle,
    admission: Option<PluginAdmission>,
    expired: Arc<AtomicBool>,
    cancel: Option<RequestBuilder>,
}

impl Drop for PendingCall {
    fn drop(&mut self) {
        let Some(cancel) = self.cancel.take() else {
            return;
        };
        if let Some(lease) = &self.lease {
            lease.mark_unconfirmed();
        }
        if self.expired.load(Ordering::Acquire) {
            return;
        }
        let admission = self.admission.clone();
        self.runtime.spawn(async move {
            if let Some(admission) = admission
                && admission.verify_for_dispatch().await.is_err()
            {
                return;
            }
            let _ = cancel.timeout(Duration::from_secs(2)).send().await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, routing::get};

    #[tokio::test]
    async fn only_a_session_bound_not_found_allows_one_fresh_handshake() {
        use reqwest::StatusCode;
        let url = Url::parse("http://127.0.0.1:1/mcp").unwrap();
        let mut http = Http::new(Client::new(), url, None, vec![]);
        assert!(
            http.check_status("initialize", StatusCode::NOT_FOUND)
                .is_err()
        );
        assert!(!http.expired());
        http.session = Some("original".into());
        let prepared = http.clone();
        for code in [StatusCode::UNAUTHORIZED, StatusCode::SERVICE_UNAVAILABLE] {
            assert!(http.check_status("tools/list", code).is_err());
            assert!(!http.expired());
        }
        http.callback_sensitive.store(true, Ordering::Release);
        assert!(
            prepared
                .check_status("tools/call", StatusCode::NOT_FOUND)
                .is_err()
        );
        assert!(http.expired());
        let mut replacement = http.replacement().unwrap();
        assert!(replacement.session.is_none());
        assert!(!replacement.expired());
        assert!(replacement.callback_sensitive.load(Ordering::Acquire));
        assert!(http.replacement().is_err());
        assert!(replacement.replacement().is_err());
        assert!(prepared.expired());
    }

    #[tokio::test]
    async fn streaming_response_counts_all_events_toward_the_limit() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move {
            let route = get(|| async {
                let progress = json!({
                    "jsonrpc":"2.0","method":"notifications/progress",
                    "params":{"text":"x".repeat(MAX_BYTES / 2)}
                });
                let reply = json!({"jsonrpc":"2.0","id":1,"result":{}});
                let events = format!("data: {progress}\n\ndata: {progress}\n\ndata: {reply}\n\n");
                ([("content-type", "text/event-stream")], events)
            });
            axum::serve(listener, Router::new().route("/", route))
                .await
                .unwrap();
        });
        let client = Client::new();
        let response = client.get(url.clone()).send().await.unwrap();
        let http = Http::new(client, url, None, vec![]);
        let error = http
            .read(response, 1, "2025-06-18", None, None)
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "MCP response too large");
        server.abort();
    }

    #[tokio::test]
    async fn failed_http_rejections_report_a_redacted_bounded_body_head() {
        use reqwest::StatusCode;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}/mcp", listener.local_addr().unwrap())).unwrap();
        let token = "z".repeat(320);
        let content = format!(
            "{{\"error\": \"{}\", \"access_token\": \"{}\"}}",
            "x".repeat(200),
            token
        );
        let server = tokio::spawn(async move {
            let route = get(move || {
                let content = content.clone();
                async move {
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        [("content-type", "application/json")],
                        content,
                    )
                }
            });
            axum::serve(listener, Router::new().route("/mcp", route))
                .await
                .unwrap();
        });
        let client = Client::new();
        let http = Http::new(client.clone(), url.clone(), None, vec![]);
        let response = client.get(url).send().await.unwrap();
        let error = http
            .check_response("tools/call", response)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("HTTP 429"), "{error}");
        assert!(error.contains("[REDACTED]"), "{error}");
        assert!(!error.contains(&token[40..80]), "a straddling secret leaked: {error}");
        let head = error.split_once(": ").map(|(_, body)| body).unwrap_or_default();
        assert!(head.chars().count() <= REJECTION_BODY_CHARS, "{head}");
        server.abort();
    }

    async fn rejection(response: axum::http::Response<reqwest::Body>) -> String {
        let url = Url::parse("http://127.0.0.1:1/mcp").unwrap();
        Http::new(Client::new(), url, None, vec![])
            .check_response("tools/call", response.into())
            .await
            .unwrap_err()
            .to_string()
    }

    async fn rejected_text(body: String) -> String {
        let response = axum::http::Response::builder()
            .status(429)
            .body(body.into())
            .unwrap();
        rejection(response).await
    }

    #[tokio::test]
    async fn a_stalled_rejection_returns_the_known_status_without_partial_text() {
        let chunks = futures_util::stream::iter([Ok::<_, std::io::Error>("first part")])
            .chain(futures_util::stream::pending());
        let response = axum::http::Response::builder()
            .status(503)
            .header("content-length", "1000")
            .body(reqwest::Body::wrap_stream(chunks))
            .unwrap();
        let error = tokio::time::timeout(Duration::from_secs(2), rejection(response))
            .await
            .expect("a diagnostic read must not wait for the RPC timeout");
        assert_eq!(error, "MCP tools/call returned HTTP 503 Service Unavailable");
    }

    #[tokio::test]
    async fn rejection_limit_counts_characters_after_redaction() {
        let prefix = "MCP tools/call returned HTTP 429 Too Many Requests: ";
        assert_eq!(
            rejected_text("é".repeat(400)).await,
            format!("{prefix}{}", "é".repeat(300))
        );
        let token = format!("ghp_{}", "x".repeat(30));
        let before = format!("{} ", "a".repeat(279));
        let body = format!("{before}{token} {}", "b".repeat(80));
        assert_eq!(
            rejected_text(body).await,
            format!("{prefix}{before}[REDACTED] {}", "b".repeat(9))
        );
        let padded = format!("{}{token}", " ".repeat(1180));
        assert_eq!(rejected_text(padded).await, format!("{prefix}[REDACTED]"));
    }

    #[tokio::test]
    async fn rejection_preview_includes_the_exact_byte_limit_even_across_chunks() {
        let status = "MCP tools/call returned HTTP 429 Too Many Requests";
        let prefix = "Server busy. ";
        let body = format!("{prefix}{}", "x".repeat(8192 - prefix.len()));
        let preview = format!("{status}: {}", &body[..300]);
        for (text, expected) in [(body.clone(), preview.as_str()), (body + "x", status)] {
            assert_eq!(rejected_text(text.clone()).await, expected);

            let (first, last) = text.split_at(prefix.len());
            let chunks = futures_util::stream::iter([
                Ok::<_, std::io::Error>(first.to_owned()),
                Ok(last.to_owned()),
            ]);
            let response = axum::http::Response::builder()
                .status(429)
                .body(reqwest::Body::wrap_stream(chunks))
                .unwrap();
            assert_eq!(rejection(response).await, expected);
        }
    }

    #[tokio::test]
    async fn oversized_rejections_never_expose_a_partial_credential() {
        let padded = format!("{}ghp_{}", " ".repeat(REJECTION_BODY_BYTES - 20), "z".repeat(30));
        let status = "MCP tools/call returned HTTP 429 Too Many Requests";
        assert_eq!(rejected_text(padded).await, status);
        let chunks = futures_util::stream::iter([
            Ok::<_, std::io::Error>(" ".repeat(REJECTION_BODY_BYTES - 2)),
            Ok("detail".to_owned()),
        ]);
        let response = axum::http::Response::builder()
            .status(429)
            .body(reqwest::Body::wrap_stream(chunks))
            .unwrap();
        assert_eq!(rejection(response).await, status);
    }

    #[tokio::test]
    async fn an_sse_rejection_body_is_never_read_or_reported() {
        use reqwest::StatusCode;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}/mcp", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move {
            let route = get(|| async {
                (
                    StatusCode::BAD_GATEWAY,
                    [("content-type", "text/event-stream")],
                    "data: {\"error\":\"stream-body\"}\n\n",
                )
            });
            axum::serve(listener, Router::new().route("/mcp", route))
                .await
                .unwrap();
        });
        let client = Client::new();
        let http = Http::new(client.clone(), url.clone(), None, vec![]);
        let response = client.get(url).send().await.unwrap();
        let error = http
            .check_response("tools/call", response)
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(error, "MCP tools/call returned HTTP 502 Bad Gateway");
        assert!(!error.contains("stream-body"), "{error}");
        server.abort();
    }
}
