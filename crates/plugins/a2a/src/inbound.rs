use super::Binding;
use a2a::{
    A2AError, Artifact, CancelTaskRequest, GetTaskRequest, JsonRpcId, JsonRpcRequest,
    JsonRpcResponse, Message, Part, Role, SendMessageRequest, SendMessageResponse, Task, TaskState,
    TaskStatus, methods,
};
use axum::{
    Extension, Json,
    body::Bytes,
    extract::{State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use mercury_gateway_core::peer_adapter::{PeerOwner, Refusal, Route};
use ring::digest::{SHA256, digest};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use subtle::ConstantTimeEq;

fn authenticate<'a>(headers: &HeaderMap, bindings: &'a [Binding]) -> Option<&'a Binding> {
    if headers.contains_key(header::ORIGIN)
        || headers.get_all(header::AUTHORIZATION).iter().count() != 1
    {
        return None;
    }
    let (scheme, token) = headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("Bearer")
        || !(32..=4096).contains(&token.len())
        || token.contains(' ')
    {
        return None;
    }
    let hash = digest(&SHA256, token.as_bytes());
    bindings
        .iter()
        .find(|b| bool::from(b.token_sha256.ct_eq(hash.as_ref())))
}

pub(super) async fn rpc(
    State(owner): State<PeerOwner>,
    Extension(bindings): Extension<Arc<Vec<Binding>>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(binding) = authenticate(&headers, &bindings) else {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
        )
            .into_response();
    };
    if !headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| {
            s.split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .eq_ignore_ascii_case("application/json")
        })
    {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    let response = match Json::<JsonRpcRequest>::from_bytes(&body) {
        Ok(Json(request)) if request.jsonrpc == "2.0" && request.id != JsonRpcId::Null => {
            let result = if headers
                .get(a2a::SVC_PARAM_VERSION)
                .is_some_and(|version| version != a2a::VERSION)
            {
                Err(A2AError::version_not_supported("requested version"))
            } else {
                dispatch(
                    &owner,
                    binding,
                    &request.method,
                    request.params.unwrap_or(Value::Null),
                )
                .await
            };
            match result {
                Ok(value) => JsonRpcResponse::success(request.id, value),
                Err(error) => JsonRpcResponse::error(request.id, error.to_jsonrpc_error()),
            }
        }
        Err(JsonRejection::JsonSyntaxError(_)) => JsonRpcResponse::error(
            JsonRpcId::Null,
            A2AError::parse_error("Invalid JSON").to_jsonrpc_error(),
        ),
        _ => JsonRpcResponse::error(
            JsonRpcId::Null,
            A2AError::invalid_request("Expected a JSON-RPC 2.0 request with an id")
                .to_jsonrpc_error(),
        ),
    };
    ([(header::CACHE_CONTROL, "no-store")], Json(response)).into_response()
}

fn missing() -> A2AError {
    A2AError::new(
        a2a::error_code::TASK_NOT_FOUND,
        "No task on this peer route",
    )
}

fn refusal(reason: Refusal) -> A2AError {
    match reason {
        Refusal::NotFound => missing(),
        Refusal::Conflict => {
            A2AError::invalid_params("Message id already used for different content")
        }
        Refusal::NotCancelable => A2AError::new(
            a2a::error_code::TASK_NOT_CANCELABLE,
            "Task cannot be canceled",
        ),
        Refusal::Invalid => A2AError::invalid_params("Invalid task parameters"),
        Refusal::Unavailable => A2AError::internal("The assigned agent is unavailable"),
    }
}

fn parse<T: DeserializeOwned>(params: Value) -> Result<T, A2AError> {
    serde_json::from_value(params)
        .map_err(|_| A2AError::invalid_params("Invalid request parameters"))
}

// The wire decoder takes the first recognized content field and drops the
// others. Check each original part before it can become a partial prompt.
fn message_text(params: &Value) -> Result<String, A2AError> {
    let parts = params["message"]["parts"]
        .as_array()
        .filter(|parts| !parts.is_empty())
        .ok_or_else(|| A2AError::invalid_params("A message needs at least one text part"))?;
    let mut text = String::new();
    for part in parts {
        if ["url", "raw", "data"]
            .iter()
            .any(|field| part.get(*field).is_some())
            || part
                .get("mediaType")
                .is_some_and(|kind| kind != "text/plain")
        {
            return Err(A2AError::content_type_not_supported());
        }
        let fragment = part["text"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| A2AError::invalid_params("Each part needs nonempty text"))?;
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(fragment);
    }
    Ok(text)
}

async fn dispatch(
    owner: &PeerOwner,
    binding: &Binding,
    method: &str,
    params: Value,
) -> Result<Value, A2AError> {
    let route = owner
        .bind(
            &binding.session_id,
            binding.route_generation,
            binding.hosted_room,
        )
        .await
        .map_err(refusal)?;
    let identity = route.identity();
    if params
        .get("tenant")
        .is_some_and(|tenant| tenant != &identity.tenant)
    {
        return Err(missing());
    }
    match method {
        methods::SEND_MESSAGE => {
            let text = message_text(&params)?;
            let send: SendMessageRequest = parse(params)?;
            let message = send.message;
            if message.role != Role::User || message.message_id.trim().is_empty() {
                return Err(A2AError::invalid_params(
                    "A user message with a stable messageId is required",
                ));
            }
            if message
                .context_id
                .as_ref()
                .is_some_and(|id| id != &identity.context_id)
            {
                return Err(missing());
            }
            if message.task_id.is_some()
                || message
                    .reference_task_ids
                    .is_some_and(|refs| !refs.is_empty())
            {
                return Err(A2AError::unsupported_operation(
                    "Send a new task in the assigned context",
                ));
            }
            for metadata in [send.metadata, message.metadata].into_iter().flatten() {
                if metadata.get("skillId").is_some_and(|skill| skill != "chat") {
                    return Err(A2AError::unsupported_operation("Unsupported skill"));
                }
            }
            let mut immediate = false;
            if let Some(config) = send.configuration {
                if config.task_push_notification_config.is_some() {
                    return Err(A2AError::push_notification_not_supported());
                }
                if config
                    .accepted_output_modes
                    .is_some_and(|m| !m.is_empty() && !m.iter().any(|m| m == "text/plain"))
                {
                    return Err(A2AError::content_type_not_supported());
                }
                if config.history_length.unwrap_or_default() < 0 {
                    return Err(A2AError::invalid_params("Invalid history length"));
                }
                immediate = config.return_immediately.unwrap_or(false);
            }
            let receipt = route
                .send(&message.message_id, &text)
                .await
                .map_err(refusal)?;
            let task = sent_task(owner, &route, receipt, immediate).await?;
            Ok(json!(SendMessageResponse::Task(task)))
        }
        methods::GET_TASK => {
            let get: GetTaskRequest = parse(params)?;
            if get.history_length.unwrap_or_default() < 0 {
                return Err(A2AError::invalid_params("Invalid history length"));
            }
            let receipt = route.task(&get.id, false).await.map_err(refusal)?;
            Ok(json!(project(receipt, &identity.context_id)?))
        }
        methods::CANCEL_TASK => {
            let cancel: CancelTaskRequest = parse(params)?;
            let receipt = route.task(&cancel.id, true).await.map_err(refusal)?;
            let task = observe(
                owner,
                &route,
                receipt,
                "Cancellation pending. Poll GetTask with the same task ID.",
            )
            .await?;
            cancel_response(task)
        }
        _ => Err(A2AError::method_not_found("Unsupported A2A method")),
    }
}

fn cancel_response(task: Task) -> Result<Value, A2AError> {
    if task.status.state != TaskState::Canceled {
        return Err(A2AError::task_not_cancelable(&task.id));
    }
    Ok(json!(task))
}

fn next_poll_delay(interval: Duration) -> Duration {
    (interval * 2).min(Duration::from_millis(500))
}

async fn sent_task(
    owner: &PeerOwner,
    route: &Route<'_>,
    receipt: Value,
    immediate: bool,
) -> Result<Task, A2AError> {
    if immediate {
        return project(receipt, &route.identity().context_id);
    }
    observe(
        owner,
        route,
        receipt,
        "Task still running. Retry with the same messageId.",
    )
    .await
}

// Wait on the existing admission. A transport disconnect drops only this observer.
async fn observe(
    owner: &PeerOwner,
    route: &Route<'_>,
    mut receipt: Value,
    timeout_message: &'static str,
) -> Result<Task, A2AError> {
    let deadline = tokio::time::sleep(Duration::from_secs(12));
    tokio::pin!(deadline);
    let mut interval = Duration::from_millis(20);
    while matches!(receipt["status"].as_str(), Some("queued" | "started")) {
        tokio::select! {
            _ = owner.stopped() => return Err(refusal(Refusal::Unavailable)),
            _ = &mut deadline => return Err(A2AError::internal(timeout_message)),
            _ = tokio::time::sleep(interval) => {}
        }
        interval = next_poll_delay(interval);
        let id = receipt["admission_id"]
            .as_str()
            .ok_or_else(A2AError::invalid_agent_response)?;
        receipt = route.task(id, false).await.map_err(refusal)?;
    }
    project(receipt, &route.identity().context_id)
}

// Do not forward raw receipts: they also contain native profile, session and provider data.
fn project(mut receipt: Value, context: &str) -> Result<Task, A2AError> {
    let id = receipt["admission_id"]
        .as_str()
        .ok_or_else(A2AError::invalid_agent_response)?
        .to_owned();
    let mut message = None;
    let state = match (receipt["status"].as_str(), receipt["outcome"].as_str()) {
        (Some("queued"), _) => TaskState::Submitted,
        (Some("started"), _) => TaskState::Working,
        // Resolving an unknown turn closes the admission without confirming its effects.
        (Some("terminal"), _) if receipt["result"]["unknown_execution"] == true => {
            message = Some(Message {
                message_id: format!("{id}:unknown"),
                context_id: Some(context.to_owned()),
                task_id: Some(id.clone()),
                role: Role::Agent,
                parts: vec![Part::text("Execution outcome is unknown.")],
                metadata: None,
                extensions: None,
                reference_task_ids: None,
            });
            TaskState::Failed
        }
        (Some("terminal"), Some("complete")) => TaskState::Completed,
        (Some("terminal"), Some("cancelled" | "interrupted")) => TaskState::Canceled,
        (Some("terminal"), _) => TaskState::Failed,
        (Some("unknown" | "parked"), _) => TaskState::InputRequired,
        _ => return Err(A2AError::invalid_agent_response()),
    };
    let artifacts = if state == TaskState::Completed {
        let Value::String(text) = receipt["result"]["text"].take() else {
            return Err(A2AError::invalid_agent_response());
        };
        Some(vec![Artifact {
            artifact_id: id.clone(),
            name: None,
            description: None,
            parts: vec![Part::text(text)],
            metadata: None,
            extensions: None,
        }])
    } else {
        None
    };
    Ok(Task {
        id,
        context_id: context.to_owned(),
        status: TaskStatus {
            state,
            message,
            timestamp: None,
        },
        artifacts,
        history: None,
        metadata: None,
    })
}

#[cfg(test)]
mod protocol_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observations_back_off_until_the_half_second_cap() {
        let mut interval = Duration::from_millis(20);
        for expected in [40, 80, 160, 320, 500, 500] {
            interval = next_poll_delay(interval);
            assert_eq!(interval, Duration::from_millis(expected));
        }
    }

    #[test]
    fn receipt_projection_preserves_task_identity_and_only_publishes_completed_text() {
        for (status, outcome, state) in [
            ("queued", "", TaskState::Submitted),
            ("started", "", TaskState::Working),
            ("unknown", "", TaskState::InputRequired),
            ("parked", "", TaskState::InputRequired),
            ("terminal", "failed", TaskState::Failed),
            ("terminal", "cancelled", TaskState::Canceled),
            ("terminal", "complete", TaskState::Completed),
        ] {
            let task = project(
                json!({
                    "admission_id":"task", "status":status, "outcome":outcome,
                    "result":{"text":"reply"}
                }),
                "context",
            )
            .unwrap();
            assert_eq!(task.id, "task");
            assert_eq!(task.context_id, "context");
            assert_eq!(task.status.state, state);
            assert!(task.status.timestamp.is_none());
            assert!(task.history.is_none());
            if state == TaskState::Completed {
                let artifacts = task.artifacts.unwrap();
                assert_eq!(artifacts.len(), 1);
                assert_eq!(artifacts[0].artifact_id, task.id);
                assert_eq!(artifacts[0].parts[0].as_text(), Some("reply"));
            } else {
                assert!(task.artifacts.is_none());
            }
        }
    }

    #[test]
    fn resolved_unknown_fails_without_confirming_cancellation_or_leaking_details() {
        let task = project(
            json!({
                "admission_id": "task-1", "status": "terminal", "outcome": "interrupted",
                "result": {"unknown_execution": true, "text": "private provider detail"}
            }),
            "context",
        )
        .unwrap();

        assert_eq!(task.status.state, TaskState::Failed);
        let message = task.status.message.as_ref().unwrap();
        assert_eq!(message.role, Role::Agent);
        assert!(message.text().unwrap().contains("unknown"));
        assert!(task.artifacts.is_none());
        assert!(!json!(task).to_string().contains("private provider detail"));
        assert_eq!(
            cancel_response(task).unwrap_err().code,
            a2a::error_code::TASK_NOT_CANCELABLE
        );
    }

    #[test]
    fn ordinary_interruption_still_confirms_cancellation() {
        let task = project(
            json!({"admission_id": "task-2", "status": "terminal", "outcome": "interrupted"}),
            "context",
        )
        .unwrap();
        assert_eq!(
            cancel_response(task).unwrap()["status"]["state"],
            "TASK_STATE_CANCELED"
        );
    }
}
