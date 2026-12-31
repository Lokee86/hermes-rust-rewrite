use super::{Connection, lock};
use axum::{
    Json, Router,
    extract::rejection::JsonRejection,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use mercury_gateway_core::messaging::{ConnectionFailure, Disposition, GatewayError, Ingress};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

pub(super) const WAKE_PATH: &str = "/raft/wake";
pub(super) const ACTIVITY_PATH: &str = "/raft/activity/drain";
pub(super) const MAX_BODY: usize = 16 * 1024;

struct BridgeState {
    ingress: Ingress,
    connection: Arc<Connection>,
}

pub(super) async fn serve(
    connection: Arc<Connection>,
    ingress: Ingress,
    cancel: CancellationToken,
) -> ConnectionFailure {
    let listener = match TcpListener::bind(("127.0.0.1", connection.settings.wake_port)).await {
        Ok(listener) => listener,
        Err(_) => return ConnectionFailure::Retryable,
    };
    let port = listener
        .local_addr()
        .map(|address| address.port())
        .unwrap_or(connection.settings.wake_port);
    if let Some(status) = lock(&connection.status).as_object_mut() {
        status.insert("wake_port".into(), json!(port));
        status.insert("ready".into(), json!(true));
    }
    if ingress.report_transport_ready(true).is_err() {
        return ConnectionFailure::Stopped;
    }
    let state = Arc::new(BridgeState {
        ingress: ingress.clone(),
        connection: connection.clone(),
    });
    let router = Router::new()
        .route(WAKE_PATH, post(wake))
        .route(ACTIVITY_PATH, post(activity))
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .with_state(state);
    let shutdown = async move {
        tokio::select! {
            _ = cancel.cancelled() => {}
            _ = ingress.intake_paused() => {}
        }
    };
    let result = axum::serve(listener, router)
        .with_graceful_shutdown(shutdown)
        .await;
    if let Some(status) = lock(&connection.status).as_object_mut() {
        status.insert("ready".into(), json!(false));
    }
    if result.is_err() {
        ConnectionFailure::Retryable
    } else {
        ConnectionFailure::Stopped
    }
}

async fn wake(
    State(state): State<Arc<BridgeState>>,
    headers: HeaderMap,
    body: Result<Json<WakeRequest>, JsonRejection>,
) -> Response {
    if matches!(&body, Err(rejection) if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE) {
        return (StatusCode::PAYLOAD_TOO_LARGE, "request body too large").into_response();
    }
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    let Ok(Json(request)) = body else {
        return bad_request("invalid JSON");
    };
    let Some(id) = wake_id(&request) else {
        return bad_request("invalid wake metadata");
    };
    match state.ingress.wake(id).await {
        Ok(receipt) => {
            if let Some(status) = lock(&state.connection.status).as_object_mut() {
                let wakes = status["wakes"].as_u64().unwrap_or(0) + 1;
                status.insert("wakes".into(), json!(wakes));
            }
            let code = wake_status(receipt.disposition);
            (
                code,
                Json(json!({
                    "id": receipt.id,
                    "disposition": receipt.disposition,
                    "repeated": receipt.repeated,
                })),
            )
                .into_response()
        }
        Err(GatewayError::Invalid | GatewayError::Unsupported) => bad_request("invalid wake"),
        Err(GatewayError::Forbidden) => (StatusCode::FORBIDDEN, "wake forbidden").into_response(),
        Err(GatewayError::Conflict) => (StatusCode::CONFLICT, "wake conflict").into_response(),
        Err(_) => unavailable(),
    }
}

async fn activity(
    State(state): State<Arc<BridgeState>>,
    headers: HeaderMap,
    body: Result<Json<ActivityRequest>, JsonRejection>,
) -> Response {
    if matches!(&body, Err(rejection) if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE) {
        return (StatusCode::PAYLOAD_TOO_LARGE, "request body too large").into_response();
    }
    if !authorized(&state, &headers) {
        return unauthorized();
    }
    let limit = match body {
        Err(JsonRejection::MissingJsonContentType(_)) => state.connection.settings.activity_limit,
        Err(_) => return bad_request("invalid JSON"),
        Ok(Json(request)) => {
            let Some(limit) = request.limit else {
                return bad_request("invalid activity limit");
            };
            let Ok(limit) = usize::try_from(limit) else {
                return bad_request("invalid activity limit");
            };
            if !(1..=128).contains(&limit) {
                return bad_request("invalid activity limit");
            }
            limit
        }
    };
    match state.ingress.drain_activity(limit).await {
        Ok(drain) => {
            if let Some(status) = lock(&state.connection.status).as_object_mut() {
                let drains = status["activity_drains"].as_u64().unwrap_or(0) + 1;
                status.insert("activity_drains".into(), json!(drains));
            }
            Json(json!({"events": drain.events, "dropped": drain.dropped})).into_response()
        }
        Err(GatewayError::Invalid | GatewayError::Unsupported) => {
            bad_request("invalid activity request")
        }
        Err(_) => unavailable(),
    }
}

pub(super) fn wake_status(disposition: Disposition) -> StatusCode {
    match disposition {
        Disposition::Accepted | Disposition::Coalesced | Disposition::Deferred => {
            StatusCode::ACCEPTED
        }
        Disposition::Conflict => StatusCode::CONFLICT,
        Disposition::Forbidden => StatusCode::FORBIDDEN,
        Disposition::Invalid | Disposition::Unsupported => StatusCode::BAD_REQUEST,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    }
}

fn authorized(state: &BridgeState, headers: &HeaderMap) -> bool {
    let presented = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .unwrap_or_default();
    if constant_time_eq(presented.as_bytes(), state.connection.token.as_bytes()) {
        return true;
    }
    if let Some(status) = lock(&state.connection.status).as_object_mut() {
        let failures = status["auth_failures"].as_u64().unwrap_or(0) + 1;
        status.insert("auth_failures".into(), json!(failures));
    }
    false
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WakeRequest {
    id: String,
    #[serde(default)]
    time: Option<Value>,
    #[serde(default)]
    attempt: Option<Value>,
}

#[derive(Deserialize)]
pub(super) struct ActivityRequest {
    #[serde(default)]
    limit: Option<u64>,
}

pub(super) fn wake_id(request: &WakeRequest) -> Option<String> {
    let id = request.id.trim();
    if id.is_empty() || id.len() > 512 || id.chars().any(char::is_control) {
        return None;
    }
    for value in [&request.time, &request.attempt].into_iter().flatten() {
        if !value.is_string() && !value.is_number() {
            return None;
        }
    }
    Some(id.to_owned())
}

pub(super) fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (left, right) in left.iter().zip(right) {
        diff |= left ^ right;
    }
    diff == 0
}

fn bad_request(message: &'static str) -> Response {
    (StatusCode::BAD_REQUEST, message).into_response()
}

fn unauthorized() -> Response {
    (StatusCode::UNAUTHORIZED, "invalid bridge token").into_response()
}

pub(super) fn unavailable() -> Response {
    (StatusCode::SERVICE_UNAVAILABLE, "gateway unavailable").into_response()
}
