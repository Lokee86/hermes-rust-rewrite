use crate::State;
use axum::{
    Json,
    body::{Body, Bytes},
    extract::State as AxumState,
    http::{HeaderMap, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use futures_util::StreamExt;
use mercury_engine::subscription::Credential;
use serde_json::json;
use std::{net::SocketAddr, sync::Arc};

/// Upstream paths this pass-through serves. Anything else is refused before a credential is read.
const ROUTES: [(&str, &str, &str); 4] = [
    ("POST", "/v1/chat/completions", "/chat/completions"),
    ("POST", "/v1/completions", "/completions"),
    ("POST", "/v1/embeddings", "/embeddings"),
    ("GET", "/v1/models", "/models"),
];

pub(crate) enum Route {
    WrongMethod,
    Unknown,
}

/// The upstream suffix for an allowed request, or why it is refused.
pub(crate) fn route(method: &str, path: &str) -> Result<&'static str, Route> {
    let Some((allowed, suffix)) = ROUTES
        .iter()
        .find(|(_, candidate, _)| *candidate == path)
        .map(|(allowed, _, suffix)| (*allowed, *suffix))
    else {
        return Err(Route::Unknown);
    };
    if allowed == method { Ok(suffix) } else { Err(Route::WrongMethod) }
}

pub(crate) fn host_name(host: &str) -> &str {
    let Some(rest) = host.strip_prefix('[') else { return host.split(':').next().unwrap_or(host) };
    let Some(end) = rest.find(']') else { return host };
    &host[..end + 2]
}

/// The `Host` header must name this machine unless the listener binds a wildcard address.
pub(crate) fn host_refusal(bind: SocketAddr, headers: &HeaderMap) -> Option<&'static str> {
    let Some(host) = headers.get(header::HOST) else { return Some("Missing Host header") };
    let name = host_name(host.to_str().unwrap_or_default());
    let bound = bind.ip().to_string();
    let bound = if bind.ip().is_ipv6() { format!("[{bound}]") } else { bound };
    let named = ["localhost", "127.0.0.1", "[::1]"]
        .iter()
        .any(|allowed| name.eq_ignore_ascii_case(allowed))
        || name.eq_ignore_ascii_case(&bound);
    (!named).then_some("The Host header does not name this proxy")
}

pub(crate) fn origin_allowed(bind: SocketAddr, origin: &str) -> bool {
    let ip = bind.ip();
    let bound = if ip.is_ipv6() { format!("[{ip}]") } else { ip.to_string() };
    let port = bind.port();
    ["localhost".to_owned(), "127.0.0.1".to_owned(), "[::1]".to_owned(), bound]
        .iter()
        .any(|host| origin.eq_ignore_ascii_case(&format!("http://{host}:{port}")))
}

/// A web page the operator did not open must not reach the proxy through the browser.
pub(crate) fn browser_refusal(bind: SocketAddr, headers: &HeaderMap) -> Option<&'static str> {
    if let Some(origin) = headers.get(header::ORIGIN) {
        if !origin_allowed(bind, origin.to_str().unwrap_or_default()) {
            return Some("The Origin header does not match this proxy");
        }
    }
    if headers
        .get("sec-fetch-site")
        .is_some_and(|site| matches!(site.as_bytes(), b"cross-site" | b"same-site"))
    {
        return Some("A browser request from another site cannot use this proxy");
    }
    None
}
/// The upstream request URL for one allowed path, keeping the provider origin and client query.
pub(crate) fn upstream_url(base: &str, suffix: &str, query: Option<&str>) -> Option<reqwest::Url> {
    let mut url = reqwest::Url::parse(&format!("{}{suffix}", base.trim_end_matches('/'))).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    if let Some(query) = query {
        url.set_query(Some(query));
    }
    Some(url)
}

fn error(status: StatusCode, kind: &'static str, code: &'static str, message: impl Into<String>) -> Response {
    (status, Json(json!({"error": {"message": message.into(), "type": kind, "code": code}}))).into_response()
}

fn unreachable_upstream() -> Response {
    error(
        StatusCode::BAD_GATEWAY,
        "server_error",
        "proxy_upstream_unreachable",
        "Could not reach the subscription provider",
    )
}

pub(crate) async fn handle(
    AxumState(state): AxumState<Arc<State>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Result<Bytes, axum::extract::rejection::BytesRejection>,
) -> Response {
    if let Some(reason) = host_refusal(state.bind, &headers).or_else(|| browser_refusal(state.bind, &headers)) {
        return error(StatusCode::FORBIDDEN, "permission_error", "proxy_request_refused", reason);
    }
    let path = uri.path();
    let suffix = match route(method.as_str(), path) {
        Ok(suffix) => suffix,
        Err(Route::WrongMethod) => {
            return error(
                StatusCode::METHOD_NOT_ALLOWED,
                "invalid_request_error",
                "method_not_allowed",
                "Use the method the upstream path expects",
            );
        }
        Err(Route::Unknown) => {
            return error(
                StatusCode::NOT_FOUND,
                "invalid_request_error",
                "unsupported_proxy_path",
                format!(
                    "Unsupported proxy path {path}. Allowed: /v1/chat/completions, /v1/completions, /v1/embeddings, /v1/models"
                ),
            );
        }
    };
    let bytes = match body {
        Ok(bytes) => bytes,
        Err(rejection) => return error(
            rejection.status(), "invalid_request_error", "invalid_body",
            "Could not read the request body within the 1 MiB limit",
        ),
    };
    forward(&state, &method, &uri, suffix, &headers, bytes).await
}

async fn forward(state: &State, method: &Method, uri: &Uri, suffix: &str, headers: &HeaderMap, bytes: Bytes) -> Response {
    let credential = match (state.resolve)(&state.root, &state.account).await {
        Ok(credential) => credential,
        Err(_) => {
            return error(
                StatusCode::UNAUTHORIZED,
                "authentication_error",
                "proxy_account_unavailable",
                match state.account.as_str() {
                    "nous" => "Sign in to Nous Portal in Provider settings",
                    _ => "Sign in to xAI Grok OAuth in Settings",
                },
            );
        }
    };
    let mut response = match send(state, method, suffix, uri.query(), headers, &bytes, &credential).await {
        Ok(response) => response,
        Err(()) => return unreachable_upstream(),
    };
    if response.status() == StatusCode::UNAUTHORIZED {
        if let Ok(rotated) = (state.resolve)(&state.root, &state.account).await {
            if rotated.access_token != credential.access_token {
                response = match send(state, method, suffix, uri.query(), headers, &bytes, &rotated).await {
                    Ok(retry) => retry,
                    Err(()) => return unreachable_upstream(),
                };
            }
        }
    }
    relay(response)
}

async fn send(
    state: &State,
    method: &Method,
    suffix: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    bytes: &Bytes,
    credential: &Credential,
) -> Result<reqwest::Response, ()> {
    let Some(url) = upstream_url(&credential.base_url, suffix, query) else { return Err(()) };
    let mut request = state.client.request(method.clone(), url).bearer_auth(&credential.access_token);
    for name in [header::CONTENT_TYPE, header::ACCEPT] {
        if let Some(value) = headers.get(&name) {
            request = request.header(name, value);
        }
    }
    request.body(bytes.clone()).send().await.map_err(|_| ())
}

/// Response headers a client needs: the media type, a refused redirect and a quota window.
const RELAYED_HEADERS: [header::HeaderName; 3] = [header::CONTENT_TYPE, header::LOCATION, header::RETRY_AFTER];

fn relay(response: reqwest::Response) -> Response {
    let status = response.status();
    let relayed = RELAYED_HEADERS
        .into_iter()
        .filter_map(|name| response.headers().get(&name).cloned().map(|value| (name, value)))
        .collect::<Vec<_>>();
    let stream = response.bytes_stream().map(|chunk| chunk.map_err(std::io::Error::other));
    let mut reply = Response::new(Body::from_stream(stream));
    *reply.status_mut() = status;
    for (name, value) in relayed {
        reply.headers_mut().insert(name, value);
    }
    reply
}
