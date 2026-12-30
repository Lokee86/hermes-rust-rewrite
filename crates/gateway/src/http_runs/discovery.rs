use super::*;

pub(super) fn routes() -> Router<Arc<Shared>> {
    Router::new()
        .route("/v1/capabilities", get(capabilities))
        .route("/v1/skills", get(skills))
        .route("/v1/toolsets", get(toolsets))
}

async fn capabilities(
    RunAccess(access): RunAccess,
    State(shared): State<Arc<Shared>>,
    q: Result<Query<ProfileQuery>, QueryRejection>,
) -> Result<Response, Response> {
    check_profile(&shared, query(q)?.profile.as_deref())?;
    let jobs = access.provider_admin();
    let local = jobs && access.audience == auth::Audience::Local;
    let root = shared.library.root().to_owned();
    let approval_mode = tokio::task::spawn_blocking(move || {
        mercury_engine::settings::ProfileSettings::load(&root)
            .map(|settings| settings.approval_mode)
            .unwrap_or_else(|_| "unknown".into())
    })
    .await
    .unwrap_or_else(|_| "unknown".into());
    let tool_policy_enforceable = approval_mode == "manual";
    let value = json!({"profile_id":shared.profile_id,"runs":true,"sessions":true,
        "run_events":true,"resume_header":"Last-Event-ID","run_stop":true,
        "features":{"run_unknown_resolution":false},
        "run_approval":true,"run_clarify":true,"approval_mode":approval_mode,
        "tool_policy_enforceable":tool_policy_enforceable,"skills":true,"toolsets":true,
        "jobs":jobs,"job_control_requires_private_ticket":local});
    Ok(result(
        Ok(with_busy_controls(value)),
        StatusCode::OK,
        &access,
    ))
}

fn with_busy_controls(mut value: Value) -> Value {
    value["run_queue"] = json!(true);
    for name in ["run_if_busy", "run_cancel", "run_steer"] {
        value["features"][name] = json!(false);
    }
    value
}

async fn skills(
    RunAccess(access): RunAccess,
    State(shared): State<Arc<Shared>>,
    q: Result<Query<ProfileQuery>, QueryRejection>,
) -> Result<Response, Response> {
    check_profile(&shared, query(q)?.profile.as_deref())?;
    let root = shared.library.root().to_owned();
    let value = tokio::task::spawn_blocking(move || {
        mercury_engine::skill_catalog::profile_summaries(&root)
    })
    .await
    .map_err(RpcError::internal)
    .and_then(|result| result.map_err(RpcError::internal))
    .map(Value::Array);
    Ok(result(value, StatusCode::OK, &access))
}

async fn toolsets(
    RunAccess(access): RunAccess,
    State(shared): State<Arc<Shared>>,
    q: Result<Query<ProfileQuery>, QueryRejection>,
) -> Result<Response, Response> {
    check_profile(&shared, query(q)?.profile.as_deref())?;
    let value = shared
        .dispatch("toolsets.list", &json!({}), &http_peer(&shared, &access))
        .await
        .map(|mut result| result["toolsets"].take());
    Ok(result(value, StatusCode::OK, &access))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_discovery_preserves_other_feature_declarations() {
        let value = with_busy_controls(json!({"runs":true,
            "features":{"run_unknown_resolution":false,"other_feature":true}}));
        assert_eq!(value["runs"], true);
        assert_eq!(value["run_queue"], true);
        assert_eq!(
            value["features"],
            json!({"run_if_busy":false,"run_cancel":false,
            "run_steer":false,"run_unknown_resolution":false,"other_feature":true})
        );
        let fresh = with_busy_controls(json!({"runs":true}));
        assert_eq!(
            fresh["features"],
            json!({"run_if_busy":false,"run_cancel":false,"run_steer":false})
        );
    }
}
