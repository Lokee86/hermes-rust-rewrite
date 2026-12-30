//! Public run IDs are locators, never credentials. Each read and control
//! checks the mounted profile, API session and the native admission.
use super::run_projection::{RunInput as Input, admit, metadata, open_api_session, session_for};
use super::*;
use axum::Extension;

pub(super) fn routes() -> Router<Arc<Shared>> {
    Router::new()
        .route("/api/sessions", post(create))
        .route("/api/sessions/{session_id}", get(reopen))
        .route("/v1/runs", post(submit))
        .route("/v1/runs/{run_id}", get(poll))
        .route("/v1/runs/{run_id}/events", get(stream))
        .route("/v1/runs/{run_id}/stop", post(stop))
        .route("/v1/runs/{run_id}/approval", post(approval))
        .route("/v1/runs/{run_id}/clarify", post(clarify))
        .layer(Extension(keys::Locks::default()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
    title: Option<String>,
}

async fn create(
    RunAccess(access): RunAccess,
    State(shared): State<Arc<Shared>>,
    headers: HeaderMap,
    q: Result<Query<ProfileQuery>, QueryRejection>,
    input: Result<Json<Create>, JsonRejection>,
) -> Result<Response, Response> {
    check_profile(&shared, query(q)?.profile.as_deref())?;
    let title = body(input)?.title;
    let key = keys::key(&headers, &access, "session")?.unwrap_or_else(run_projection::request_id);
    let response = async {
        let id = open_api_session(&shared, &access, &key, title).await?;
        let session = session_for(&shared, &access, &id).await?;
        Ok(metadata(&session))
    }
    .await;
    Ok(result(response, StatusCode::CREATED, &access))
}

async fn reopen(
    RunAccess(access): RunAccess,
    State(shared): State<Arc<Shared>>,
    path: Result<Path<String>, PathRejection>,
    q: Result<Query<ProfileQuery>, QueryRejection>,
) -> Result<Response, Response> {
    check_profile(&shared, query(q)?.profile.as_deref())?;
    let id = route_path(path)?;
    let response = session_for(&shared, &access, &id)
        .await
        .map(|session| metadata(&session));
    Ok(result(response, StatusCode::OK, &access))
}

async fn start(
    shared: &Arc<Shared>,
    access: &auth::Access,
    locks: &keys::Locks,
    key: Option<String>,
    input: Input,
) -> Result<(Run, bool), RpcError> {
    input.validate()?;
    if let Some(session) = &input.session_id {
        session_for(shared, access, session).await?;
    }
    let Some(key) = key else {
        return admit(shared, access, &run_projection::request_id(), input).await;
    };
    let reservation = locks
        .reserve(shared, &key, keys::digest(&json!(input)))
        .await?;
    if let Some(id) = &reservation.run_id {
        return Ok((Run::lookup(shared, access, id).await?, true));
    }
    match admit(shared, access, &key, input).await {
        Ok((run, replayed)) => {
            reservation.publish(&run.id(shared)).await?;
            Ok((run, replayed))
        }
        Err(error) => {
            // Keep uncertain writes fenced. Confirmed pre-admission refusals
            // may be retried without leaving a conflicting request binding.
            if error.code != -32603 && error.data["reason"] != "admission_conflict" {
                reservation.release().await?;
            }
            Err(error)
        }
    }
}

async fn submit(
    RunAccess(access): RunAccess,
    State(shared): State<Arc<Shared>>,
    Extension(locks): Extension<keys::Locks>,
    headers: HeaderMap,
    q: Result<Query<ProfileQuery>, QueryRejection>,
    input: Result<Json<Input>, JsonRejection>,
) -> Result<Response, Response> {
    check_profile(&shared, query(q)?.profile.as_deref())?;
    let key = keys::key(&headers, &access, "run")?;
    let input = body(input)?;
    // Hold the reservation through settlement even if the HTTP transport drops.
    let work = tokio::spawn(async move {
        let (value, replay) = match start(&shared, &access, &locks, key, input).await {
            Ok((run, replayed)) => (
                Ok(json!({"status":"started","run_id":run.id(&shared),
                "session_id":run.session,"admission_id":run.admission})),
                replayed,
            ),
            Err(error) => (Err(error), false),
        };
        let mut response = result(value, StatusCode::ACCEPTED, &access);
        if replay && response.status().is_success() {
            response.headers_mut().insert(
                "idempotency-replayed",
                header::HeaderValue::from_static("true"),
            );
        }
        response
    });
    work.await.map_err(|_| {
        failure(
            StatusCode::INTERNAL_SERVER_ERROR,
            -32603,
            "internal_error",
            "Run submission interrupted",
        )
    })
}

pub(super) fn status(snapshot: &Value) -> &'static str {
    let receipt = &snapshot["receipt"];
    match receipt["status"].as_str() {
        Some("terminal") => match receipt["outcome"].as_str() {
            Some("complete") => "completed",
            Some("cancelled") => "cancelled",
            Some("interrupted") => "interrupted",
            _ => "failed",
        },
        Some("unknown") => "unknown",
        Some("parked") => "parked",
        Some("queued") => "queued",
        _ if snapshot["open_requests"][0]["kind"] == "clarification" => "waiting_for_clarification",
        _ if !snapshot["open_requests"][0].is_null() => "waiting_for_approval",
        _ => "started",
    }
}

pub(super) fn end_event(status: &str) -> Option<&'static str> {
    match status {
        "completed" => Some("run.completed"),
        "failed" => Some("run.failed"),
        "interrupted" => Some("run.interrupted"),
        "cancelled" => Some("run.cancelled"),
        "parked" => Some("run.parked"),
        _ => None,
    }
}

pub(super) fn view(id: &str, snapshot: Value) -> Value {
    let receipt = &snapshot["receipt"];
    let result = &receipt["result"];
    let error = result
        .get("error")
        .filter(|v| !v.is_null())
        .or_else(|| result.get("reason"));
    let recovery = (receipt["status"] == "unknown").then(|| {
        json!({
            "required":true,"interface":"native_gateway","method":"prompt.resolve_unknown",
            "params":{"session_id":receipt["ref"]["session_id"],
                "admission_id":receipt["admission_id"],
                "execution_generation":receipt["execution_generation"]}
        })
    });
    json!({"object":"hermes.run","run_id":id,"session_id":receipt["ref"]["session_id"],
        "admission_id":receipt["admission_id"],"model":snapshot["model"],"status":status(&snapshot),
        "output":result["text"],"error":error,"receipt":receipt,"recovery":recovery,"pending_controls":snapshot["open_requests"],
        "messages":snapshot["messages"],"last_sequence":snapshot["last_sequence"],
        "replay_epoch":snapshot["replay_epoch"],"snapshot_required":snapshot["snapshot_required"]})
}

struct Target {
    access: auth::Access,
    run: Run,
    id: String,
}

impl FromRequestParts<Arc<Shared>> for Target {
    type Rejection = Response;
    async fn from_request_parts(parts: &mut Parts, shared: &Arc<Shared>) -> Result<Self, Response> {
        let RunAccess(access) = RunAccess::from_request_parts(parts, shared).await?;
        let id = route_path(Path::<String>::from_request_parts(parts, shared).await)?;
        let run = Run::lookup(shared, &access, &id)
            .await
            .map_err(|e| result(Err(e), StatusCode::OK, &access))?;
        let id = run.id(shared);
        Ok(Self { access, run, id })
    }
}

async fn poll(
    target: Target,
    State(shared): State<Arc<Shared>>,
    q: Result<Query<ProfileQuery>, QueryRejection>,
) -> Result<Response, Response> {
    check_profile(&shared, query(q)?.profile.as_deref())?;
    let response = target
        .run
        .snapshot(&shared, 0, None)
        .await
        .map(|s| view(&target.id, s));
    Ok(result(response, StatusCode::OK, &target.access))
}

async fn stream(
    target: Target,
    State(shared): State<Arc<Shared>>,
    headers: HeaderMap,
    q: Result<Query<events::Watch>, QueryRejection>,
) -> Result<Response, Response> {
    events::watch(shared, target.access, target.run, headers, query(q)?).await
}

async fn stop(
    target: Target,
    State(shared): State<Arc<Shared>>,
    q: Result<Query<ProfileQuery>, QueryRejection>,
) -> Result<Response, Response> {
    check_profile(&shared, query(q)?.profile.as_deref())?;
    let response = async {
        target.run.cancel(&shared, &target.access).await?;
        let snapshot = target.run.snapshot(&shared, 0, None).await?;
        let ended = end_event(status(&snapshot)).is_some();
        let mut value = view(&target.id, snapshot);
        if !ended {
            value["status"] = json!("stopping")
        }
        Ok(value)
    }
    .await;
    Ok(result(response, StatusCode::OK, &target.access))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Decision {
    request_id: String,
    execution_generation: u64,
    choice: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Answer {
    request_id: String,
    execution_generation: u64,
    answer: String,
}

impl Target {
    async fn control(
        self,
        shared: &Shared,
        request: &str,
        generation: u64,
        response: messaging::Response,
    ) -> Response {
        let outcome = shared
            .control_http_run(
                &self.run.session,
                &self.run.admission,
                request,
                generation,
                &response,
                &self.access.effect_actor(),
            )
            .await;
        result(outcome, StatusCode::OK, &self.access)
    }
}

async fn approval(
    target: Target,
    State(shared): State<Arc<Shared>>,
    q: Result<Query<ProfileQuery>, QueryRejection>,
    input: Result<Json<Decision>, JsonRejection>,
) -> Result<Response, Response> {
    check_profile(&shared, query(q)?.profile.as_deref())?;
    let input = body(input)?;
    let decision = match input.choice.as_str() {
        "once" => messaging::Response::Approve,
        "deny" => messaging::Response::Deny,
        _ => return Err(invalid("choice must be once or deny")),
    };
    Ok(target
        .control(
            &shared,
            &input.request_id,
            input.execution_generation,
            decision,
        )
        .await)
}

async fn clarify(
    target: Target,
    State(shared): State<Arc<Shared>>,
    q: Result<Query<ProfileQuery>, QueryRejection>,
    input: Result<Json<Answer>, JsonRejection>,
) -> Result<Response, Response> {
    check_profile(&shared, query(q)?.profile.as_deref())?;
    let input = body(input)?;
    Ok(target
        .control(
            &shared,
            &input.request_id,
            input.execution_generation,
            messaging::Response::Clarify(input.answer),
        )
        .await)
}

#[cfg(test)]
#[path = "public_tests.rs"]
mod tests;
