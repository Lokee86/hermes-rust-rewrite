use super::*;
use reqwest::{RequestBuilder, StatusCode};

fn get(client: &reqwest::Client, g: &RunningGateway, path: &str) -> RequestBuilder {
    client
        .get(format!("{}{path}", g.http_url()))
        .bearer_auth(g.token())
}

fn post(client: &reqwest::Client, g: &RunningGateway, path: &str) -> RequestBuilder {
    client
        .post(format!("{}{path}", g.http_url()))
        .bearer_auth(g.token())
}

async fn send(request: RequestBuilder, expected: StatusCode) -> Value {
    let response = request.send().await.unwrap();
    let code = response.status();
    let body = response.text().await.unwrap();
    assert_eq!(code, expected, "{body}");
    serde_json::from_str(&body).unwrap()
}

async fn started(client: &reqwest::Client, g: &RunningGateway, input: &str, key: &str) -> Value {
    send(
        post(client, g, "/v1/runs")
            .header("Idempotency-Key", key)
            .json(&json!({"input":input})),
        StatusCode::ACCEPTED,
    )
    .await
}

fn route(run: &Value) -> String {
    format!("/v1/runs/{}", run["run_id"].as_str().unwrap())
}

async fn wait(client: &reqwest::Client, g: &RunningGateway, path: &str, want: &str) -> Value {
    timeout(Duration::from_secs(15), async {
        loop {
            let value = send(get(client, g, path), StatusCode::OK).await;
            if value["status"] == want {
                return value;
            }
            assert!(
                matches!(
                    value["status"].as_str(),
                    Some(
                        "queued"
                            | "started"
                            | "waiting_for_approval"
                            | "waiting_for_clarification"
                            | "stopping"
                    )
                ),
                "{value}"
            );
            sleep(Duration::from_millis(40)).await;
        }
    })
    .await
    .unwrap()
}

pub(super) async fn frame(request: RequestBuilder, want: &str) -> (String, Value) {
    timeout(Duration::from_secs(15), async {
        let mut response = request.send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/event-stream"
        );
        let mut buffer = Vec::new();
        while let Some(chunk) = response.chunk().await.unwrap() {
            buffer.extend_from_slice(&chunk);
            while let Some(end) = buffer.windows(2).position(|window| window == b"\n\n") {
                let bytes = buffer.drain(..end + 2).collect::<Vec<_>>();
                let frame = std::str::from_utf8(&bytes).unwrap();
                let field = |name: &str| {
                    frame
                        .lines()
                        .find_map(|s| s.strip_prefix(name))
                        .map(str::trim)
                };
                if field("event:") == Some(want) {
                    return (
                        field("id:").unwrap().to_owned(),
                        serde_json::from_str(field("data:").unwrap()).unwrap(),
                    );
                }
            }
        }
        panic!("stream ended before {want}")
    })
    .await
    .unwrap()
}

fn old_handle(scope: &str, run: &Value) -> String {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    let value = json!([scope, run["session_id"], run["admission_id"]]);
    format!("run_{}", URL_SAFE_NO_PAD.encode(value.to_string()))
}

// Recreate the key binding an earlier release left behind. Change just the
// pointer in the stopped profile and keep the original request fingerprint.
fn save_legacy_binding(home: &std::path::Path, run: &Value) {
    use mercury_engine::db::{open, read_document, write_document};
    let profile = mercury_gateway::owner::profile_id(home).unwrap();
    let mut db = open(home).unwrap();
    let mut changed = 0;
    for stripe in 0..32 {
        let name = format!("public-run-keys-{stripe}");
        let Some(before) = read_document(&mut db, &name).unwrap() else {
            continue;
        };
        let mut after = before.clone();
        for (_, _, body) in &mut after.records {
            let mut binding: Value = serde_json::from_str(body).unwrap();
            if binding["run_id"] == run["run_id"] {
                binding["run_id"] = json!(old_handle(&profile, run));
                *body = binding.to_string();
                changed += 1;
            }
        }
        if after != before {
            write_document(&mut db, &name, Some(&before), &after).unwrap();
        }
    }
    assert_eq!(changed, 1);
}

// Existing clients can present old handles and matching stream cursors after
// an upgrade. Every response must use the public handle, including old URLs.
#[tokio::test]
async fn hosted_run_handles_keep_paths_private_and_resume_legacy_requests() {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    let sandbox = TempDir::new().unwrap();
    let profiles = Library::open(sandbox.path().join("data")).unwrap();
    let home = profiles.create_profile("run-handles").unwrap().path;
    let profile = mercury_gateway::owner::profile_id(&home).unwrap();
    let host = GatewayHost::bind(([127, 0, 0, 1], 0).into()).await.unwrap();
    let provider = Provider::start().await;
    let start = || host.start_profile(GatewayConfig::new(&home, provider.config()));
    let owner = start().await.unwrap();
    let client = http();
    let submit = |base: String, token: String| {
        client
            .post(format!("{base}/v1/runs"))
            .bearer_auth(token)
            .header("Idempotency-Key", "hosted-retry")
            .json(&json!({"input":"provider refusal fixture"}))
    };
    let token = owner.local_token().await.unwrap();
    let run = send(
        submit(owner.api_base_url(), token.clone()),
        StatusCode::ACCEPTED,
    )
    .await;
    let old = old_handle(&profile, &run);
    let foreign = old_handle("a-different-profile", &run);
    let canonical = run["run_id"].as_str().unwrap();
    let raw = URL_SAFE_NO_PAD
        .decode(canonical.strip_prefix("run_").unwrap())
        .unwrap();
    let tuple: [String; 3] = serde_json::from_slice(&raw).unwrap();
    assert!(
        !tuple[0].contains(&profile),
        "run handle exposes the profile path"
    );
    assert!(tuple[0].starts_with("home:"));
    assert_eq!(tuple[1], run["session_id"]);
    assert_eq!(tuple[2], run["admission_id"]);

    let stream = format!("{}{}/events", owner.api_base_url(), route(&run));
    let (resume, _) = frame(client.get(stream).bearer_auth(token), "run.failed").await;
    owner.drain(Duration::from_secs(5)).await.unwrap();
    save_legacy_binding(&home, &run);
    let reopened = start().await.unwrap();
    let token = reopened.local_token().await.unwrap();
    let retry = submit(reopened.api_base_url(), token.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(retry.status(), StatusCode::ACCEPTED);
    assert_eq!(retry.headers()["idempotency-replayed"], "true");
    assert_eq!(retry.json::<Value>().await.unwrap(), run);

    let base = reopened.api_base_url();
    let fetch = |id: &str| {
        client
            .get(format!("{base}/v1/runs/{id}"))
            .bearer_auth(&token)
    };
    let saved = send(fetch(&old), StatusCode::OK).await;
    assert_eq!(saved["run_id"], canonical);
    assert_eq!(saved["status"], "failed");
    send(fetch(&foreign), StatusCode::NOT_FOUND).await;

    let cursor: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(resume).unwrap()).unwrap();
    let legacy_cursor = |id: &str| URL_SAFE_NO_PAD.encode(json!([id, cursor[1]]).to_string());
    assert_eq!(cursor[0], canonical);
    let stream = format!("{old}/events");
    let missing_epoch = URL_SAFE_NO_PAD
        .encode(json!([canonical, {"epoch":null,"sequence":0,"terminal":false}]).to_string());
    send(
        fetch(&stream).header("last-event-id", missing_epoch),
        StatusCode::BAD_REQUEST,
    )
    .await;
    send(
        fetch(&stream).header("last-event-id", legacy_cursor(&foreign)),
        StatusCode::BAD_REQUEST,
    )
    .await;
    let resumed = fetch(&stream)
        .header("last-event-id", legacy_cursor(&old))
        .send()
        .await
        .unwrap();
    assert_eq!(resumed.status(), StatusCode::NO_CONTENT);
    let (next, event) = frame(fetch(&stream), "run.failed").await;
    assert_eq!(event["run_id"], canonical);
    let next: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(next).unwrap()).unwrap();
    assert_eq!(next[0], canonical);
    assert_eq!(provider.requests.load(Ordering::Relaxed), 1);
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn replay_stream_and_restart_share_one_admission_and_one_approval() {
    let home = TempDir::new().unwrap();
    manual_approvals(home.path());
    let provider = Provider::start().await;
    let g = launch(home.path(), &provider).await;
    let client = http();
    let request = || started(&client, &g, "echo after approval", "public-retry");
    let (a, b) = tokio::join!(request(), request());
    assert_eq!(a, b);
    let path = route(&a);
    let stream = format!("{path}/events");
    let (cursor, prompt) = frame(get(&client, &g, &stream), "approval.request").await;
    let pending = wait(&client, &g, &path, "waiting_for_approval").await;
    let control = &pending["pending_controls"][0];
    assert_eq!(prompt["payload"]["prompt_id"], control["prompt_id"]);
    assert_eq!(provider.requests.load(Ordering::Relaxed), 1);
    let payload = json!({"request_id":control["prompt_id"],"execution_generation":control["execution_generation"],"choice":"once"});
    let approval = || post(&client, &g, &format!("{path}/approval")).json(&payload);
    let mut stale = payload.clone();
    stale["execution_generation"] = json!(0);
    send(
        post(&client, &g, &format!("{path}/approval")).json(&stale),
        StatusCode::CONFLICT,
    )
    .await;
    send(approval(), StatusCode::OK).await;
    let (last, done) = frame(
        get(&client, &g, &stream).header("Last-Event-ID", &cursor),
        "run.completed",
    )
    .await;
    let (_, tool) = frame(
        get(&client, &g, &stream).header("Last-Event-ID", &cursor),
        "tool.completed",
    )
    .await;
    assert_eq!(tool["tool"], "terminal");
    assert_eq!(tool["error"], false);
    assert!(
        tool["preview"]
            .as_str()
            .unwrap()
            .contains("http-run-fixture")
    );
    assert!(tool.get("payload").is_none());
    let poll = wait(&client, &g, &path, "completed").await;
    assert_eq!(done["receipt"], poll["receipt"]);
    assert_eq!(poll["output"], "Approved command completed.");
    let stale = send(approval(), StatusCode::CONFLICT).await;
    assert!(stale["error"]["data"]["reason"].is_string());
    assert_eq!(
        get(&client, &g, &stream)
            .header("last-event-id", last)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    let native = format!(
        "/api/sessions/{}/runs/{}",
        a["session_id"].as_str().unwrap(),
        a["admission_id"].as_str().unwrap()
    );
    assert_eq!(
        send(get(&client, &g, &native), StatusCode::OK).await["receipt"],
        poll["receipt"]
    );
    g.shutdown().await.unwrap();

    let g = launch(home.path(), &provider).await;
    let retry = post(&client, &g, "/v1/runs")
        .header("Idempotency-Key", "public-retry")
        .json(&json!({"input":"echo after approval"}))
        .send()
        .await
        .unwrap();
    assert_eq!(retry.status(), StatusCode::ACCEPTED);
    assert_eq!(retry.headers()["idempotency-replayed"], "true");
    assert_eq!(retry.json::<Value>().await.unwrap(), a);
    let (_, after) = frame(
        get(&client, &g, &stream).query(&[("cursor", cursor)]),
        "run.completed",
    )
    .await;
    assert_eq!(after["receipt"], done["receipt"]);
    let reopened = send(
        get(
            &client,
            &g,
            &format!("/api/sessions/{}", a["session_id"].as_str().unwrap()),
        ),
        StatusCode::OK,
    )
    .await;
    assert_eq!(reopened["id"], a["session_id"]);
    let conflict = send(
        post(&client, &g, "/v1/runs")
            .header("Idempotency-Key", "public-retry")
            .json(&json!({"input":"a different request"})),
        StatusCode::CONFLICT,
    )
    .await;
    assert_eq!(
        conflict["error"]["data"]["reason"],
        "idempotency_key_conflict"
    );
    assert_eq!(provider.requests.load(Ordering::Relaxed), 2);
    g.shutdown().await.unwrap();
}

#[tokio::test]
async fn clarification_uses_the_exact_request_and_cannot_be_repeated_or_redirected() {
    let home = TempDir::new().unwrap();
    let provider = Provider::start().await;
    let g = launch(home.path(), &provider).await;
    let client = http();
    let a = started(&client, &g, "ask my choice", "clarification-key").await;
    let path = route(&a);
    let pending = wait(&client, &g, &path, "waiting_for_clarification").await;
    let control = &pending["pending_controls"][0];
    let url = format!("{path}/clarify");
    let answer = json!({"request_id":control["request_id"],"execution_generation":control["execution_generation"],"answer":"choice-blue"});
    send(
        post(&client, &g, &format!("{url}?profile=other")).json(&answer),
        StatusCode::FORBIDDEN,
    )
    .await;
    let mut wrong = answer.clone();
    wrong["request_id"] = json!("foreign");
    send(post(&client, &g, &url).json(&wrong), StatusCode::CONFLICT).await;
    send(post(&client, &g, &url).json(&answer), StatusCode::OK).await;
    let finished = wait(&client, &g, &path, "completed").await;
    assert_eq!(finished["output"], "Blue confirmed.");
    send(post(&client, &g, &url).json(&answer), StatusCode::CONFLICT).await;
    assert_eq!(provider.requests.load(Ordering::Relaxed), 2);
    g.shutdown().await.unwrap();
}

#[tokio::test]
async fn cancellation_and_failure_settle_once_and_resume_from_the_same_receipt() {
    let home = TempDir::new().unwrap();
    manual_approvals(home.path());
    let provider = Provider::start().await;
    let client = http();
    let g = launch(home.path(), &provider).await;
    let a = started(&client, &g, "stop before approval", "cancel-me").await;
    let path = route(&a);
    let (cursor, _) = frame(
        get(&client, &g, &format!("{path}/events")),
        "approval.request",
    )
    .await;
    let next = send(
        post(&client, &g, "/v1/runs")
            .json(&json!({"session_id":a["session_id"],"input":"queue me","queued":true})),
        StatusCode::ACCEPTED,
    )
    .await;
    let queued = route(&next);
    assert_eq!(
        send(get(&client, &g, &queued), StatusCode::OK).await["status"],
        "queued"
    );
    send(
        get(&client, &g, &format!("{queued}/events")).header("Last-Event-ID", &cursor),
        StatusCode::BAD_REQUEST,
    )
    .await;
    send(post(&client, &g, &format!("{queued}/stop")), StatusCode::OK).await;
    assert_eq!(
        send(get(&client, &g, &queued), StatusCode::OK).await["status"],
        "cancelled"
    );
    assert_eq!(
        send(get(&client, &g, &path), StatusCode::OK).await["status"],
        "waiting_for_approval"
    );
    let native = format!(
        "/api/sessions/{}/runs/{}",
        a["session_id"].as_str().unwrap(),
        a["admission_id"].as_str().unwrap()
    );
    send(post(&client, &g, &format!("{native}/stop")), StatusCode::OK).await;
    let interruption = wait_for_terminal(
        &client,
        &g,
        a["session_id"].as_str().unwrap(),
        a["admission_id"].as_str().unwrap(),
    )
    .await;
    let stopped = send(get(&client, &g, &path), StatusCode::OK).await;
    assert!(
        matches!(
            stopped["status"].as_str(),
            Some("interrupted" | "cancelled")
        ),
        "{stopped}"
    );
    assert_eq!(stopped["receipt"], interruption["receipt"]);
    let bad = started(&client, &g, "provider refusal fixture", "provider_error").await;
    let failed = wait(&client, &g, &route(&bad), "failed").await;
    assert!(failed["error"].is_string(), "{failed}");
    g.shutdown().await.unwrap();

    let g = launch(home.path(), &provider).await;
    for (path, result) in [
        (&path, stopped),
        (&route(&bad), failed),
        (
            &queued,
            send(get(&client, &g, &queued), StatusCode::OK).await,
        ),
    ] {
        let status = result["status"].as_str().unwrap();
        let (_, event) = frame(
            get(&client, &g, &format!("{path}/events")),
            &format!("run.{status}"),
        )
        .await;
        let poll = send(get(&client, &g, path), StatusCode::OK).await;
        for field in ["status", "error", "receipt"] {
            assert_eq!(event[field], result[field]);
            assert_eq!(poll[field], result[field]);
        }
    }
    g.shutdown().await.unwrap();
}

#[tokio::test]
async fn public_session_keys_are_scoped_and_foreign_native_sessions_stay_private() {
    let home = TempDir::new().unwrap();
    let other = new_session(home.path());
    let provider = Provider::start().await;
    let client = http();
    let g = launch(home.path(), &provider).await;
    let create = || {
        post(&client, &g, "/api/sessions")
            .header("idempotency-key", "identity")
            .json(&json!({"title":"Public session"}))
    };
    let a = send(create(), StatusCode::CREATED).await;
    let b = send(create(), StatusCode::CREATED).await;
    assert_eq!(a["id"], b["id"]);
    let path = format!("/api/sessions/{}", a["id"].as_str().unwrap());
    assert_eq!(
        send(get(&client, &g, &path), StatusCode::OK).await["title"],
        "Public session"
    );
    send(
        get(&client, &g, &format!("/api/sessions/{other}")),
        StatusCode::CONFLICT,
    )
    .await;
    for key in ["two words".into(), "x".repeat(256)] {
        send(
            post(&client, &g, "/v1/runs")
                .header("Idempotency-Key", key)
                .json(&json!({"input":"bad"})),
            StatusCode::BAD_REQUEST,
        )
        .await;
    }
    send(
        post(&client, &g, "/v1/runs")
            .header("Idempotency-Key", "one")
            .header("Idempotency-Key", "two")
            .json(&json!({"input":"bad"})),
        StatusCode::BAD_REQUEST,
    )
    .await;
    send(
        post(&client, &g, "/v1/runs").json(&json!({"input":"bad","cwd":"/"})),
        StatusCode::BAD_REQUEST,
    )
    .await;
    send(
        post(&client, &g, "/v1/runs?profile=foreign").json(&json!({"input":"bad"})),
        StatusCode::FORBIDDEN,
    )
    .await;
    let request = |id: &Value| {
        post(&client, &g, "/v1/runs")
            .header("Idempotency-Key", "same-key")
            .json(&json!({"input":"ask my choice","session_id":id}))
    };
    send(request(&json!(other)), StatusCode::CONFLICT).await;
    assert_eq!(provider.requests.load(Ordering::Relaxed), 0);
    let allowed = send(request(&a["id"]), StatusCode::ACCEPTED).await;
    assert_eq!(allowed["session_id"], a["id"]);
    let second = send(
        post(&client, &g, "/api/sessions").json(&json!({})),
        StatusCode::CREATED,
    )
    .await;
    send(request(&second["id"]), StatusCode::CONFLICT).await;
    let run = route(&allowed);
    wait(&client, &g, &run, "waiting_for_clarification").await;
    send(
        get(&client, &g, &format!("{run}/events")).header("Last-Event-ID", "bad"),
        StatusCode::BAD_REQUEST,
    )
    .await;
    send(
        get(&client, &g, &format!("{run}/events?cursor=bogus")).header("Last-Event-ID", "another"),
        StatusCode::BAD_REQUEST,
    )
    .await;
    send(
        get(&client, &g, "/v1/runs/run_malformed"),
        StatusCode::NOT_FOUND,
    )
    .await;
    send(post(&client, &g, &format!("{run}/stop")), StatusCode::OK).await;
    assert_eq!(provider.requests.load(Ordering::Relaxed), 1);
    g.shutdown().await.unwrap();
}

#[tokio::test]
async fn job_mutations_require_one_private_grant_each_and_share_the_profile_scheduler() {
    let sandbox = TempDir::new().unwrap();
    let profiles = Library::open(sandbox.path().join("data")).unwrap();
    let home = profiles.create_profile("jobs-one").unwrap().path;
    let other = profiles.create_profile("jobs-two").unwrap().path;
    let provider = Provider::start().await;
    let client = http();
    let host = GatewayHost::bind(([127, 0, 0, 1], 0).into()).await.unwrap();
    let owner = host
        .start_profile(GatewayConfig::new(&home, provider.config()))
        .await
        .unwrap();
    let second = host
        .start_profile(GatewayConfig::new(&other, provider.config()))
        .await
        .unwrap();
    let token = owner.local_token().await.unwrap();
    let base = owner.api_base_url();
    let jobs = format!("{base}/api/jobs");
    let draft = json!({"name":"Morning","prompt":"Scheduled question","schedule":"0 9 * * *","paused":true});
    let new = || client.post(&jobs).bearer_auth(&token).json(&draft);
    send(new(), StatusCode::FORBIDDEN).await;
    let ticket = owner.job_ticket().await.unwrap();
    let wrong = client
        .post(format!("{}/api/jobs", second.api_base_url()))
        .bearer_auth(second.local_token().await.unwrap())
        .header("X-Mercury-Job-Ticket", &ticket)
        .json(&draft);
    send(wrong, StatusCode::FORBIDDEN).await;
    let row = send(
        new().header("X-Mercury-Job-Ticket", &ticket),
        StatusCode::CREATED,
    )
    .await;
    send(
        new().header("X-Mercury-Job-Ticket", &ticket),
        StatusCode::FORBIDDEN,
    )
    .await;
    assert_eq!(row["enabled"], false);
    let id = row["id"].as_str().unwrap();
    let job = format!("{jobs}/{id}");
    let inspect = || client.get(&job).bearer_auth(&token);
    let view = send(inspect(), StatusCode::OK).await;
    assert_eq!(view["prompt"], draft["prompt"]);
    assert!(view.get("script").is_none() && view.get("workdir").is_none());
    let change = |action: &str, ticket: String| {
        client
            .post(format!("{job}/{action}"))
            .bearer_auth(&token)
            .header("X-Mercury-Job-Ticket", ticket)
    };
    let running = send(
        change("resume", owner.job_ticket().await.unwrap()),
        StatusCode::OK,
    )
    .await;
    assert_eq!(running["enabled"], true);
    let paused = send(
        change("pause", owner.job_ticket().await.unwrap()),
        StatusCode::OK,
    )
    .await;
    assert_eq!(paused["enabled"], false);
    let list = send(client.get(&jobs).bearer_auth(&token), StatusCode::OK).await;
    assert_eq!(list["count"], 1);
    let ws = GatewayClient::new(ClientOptions::default());
    owner.connect(&ws).await.unwrap();
    let native = ws
        .request("cron.status", json!({"job_id":id}))
        .await
        .unwrap();
    assert_eq!(native["job"]["name"], "Morning");
    assert_eq!(native["job"]["enabled"], false);
    let trigger = |ticket| change("run", ticket).header("Idempotency-Key", "one-firing");
    let first = send(
        trigger(owner.job_ticket().await.unwrap()),
        StatusCode::ACCEPTED,
    )
    .await;
    let second = send(
        trigger(owner.job_ticket().await.unwrap()),
        StatusCode::ACCEPTED,
    )
    .await;
    assert_eq!(first["run_id"], second["run_id"]);
    assert_eq!(
        ws.request("cron.status", json!({"job_id":id}))
            .await
            .unwrap()["count"],
        1
    );
    let remove = client
        .delete(&job)
        .bearer_auth(&token)
        .header("X-Mercury-Job-Ticket", owner.job_ticket().await.unwrap());
    send(remove, StatusCode::OK).await;
    send(inspect(), StatusCode::NOT_FOUND).await;
    ws.close();
    host.shutdown().await.unwrap();
}

#[tokio::test]
async fn discovery_uses_profile_preferences_and_never_publishes_skill_contents() {
    let home = TempDir::new().unwrap();
    let client = http();
    let provider = Provider::start().await;
    let g = launch(home.path(), &provider).await;
    let id = mercury_engine::skill_catalog::entries()
        .iter()
        .find(|entry| entry.name == "apple-notes" && entry.source == "built-in")
        .unwrap()
        .id
        .as_str();
    let on = |list: &Value| {
        list.as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == format!("catalog:{id}"))
    };
    let skills = || get(&client, &g, "/v1/skills");
    let rows = send(skills(), StatusCode::OK).await;
    assert!(on(&rows));
    for row in rows.as_array().unwrap() {
        assert!(
            row.as_object()
                .unwrap()
                .keys()
                .all(|name| matches!(name.as_str(), "id" | "description" | "category" | "name"))
        );
    }
    mercury_engine::skill_catalog::enable(home.path(), id, false).unwrap();
    assert!(!on(&send(skills(), StatusCode::OK).await));
    let prefs = json!({"skill_tools":false,"terminal_tools":false});
    ProfileSettings::update(home.path(), prefs.as_object().unwrap()).unwrap();
    assert_eq!(send(skills(), StatusCode::OK).await, json!([]));
    let tools = send(get(&client, &g, "/v1/toolsets"), StatusCode::OK).await;
    let terminal = tools
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "terminal")
        .unwrap();
    assert_eq!(terminal["enabled"], false);
    let capabilities = send(get(&client, &g, "/v1/capabilities"), StatusCode::OK).await;
    assert_eq!(capabilities["run_approval"], true);
    assert_eq!(capabilities["approval_mode"], "smart");
    assert_eq!(capabilities["tool_policy_enforceable"], false);
    for path in [
        "/v1/skills",
        "/v1/toolsets",
        "/v1/capabilities",
        "/api/jobs",
    ] {
        assert_eq!(
            client
                .get(format!("{}{path}", g.http_url()))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        send(
            get(&client, &g, &format!("{path}?profile=foreign")),
            StatusCode::FORBIDDEN,
        )
        .await;
    }
    g.shutdown().await.unwrap();
}

#[tokio::test]
async fn busy_controls_queue_without_steering_or_interrupting_the_active_run() {
    let home = TempDir::new().unwrap();
    manual_approvals(home.path());
    let provider = Provider::start().await;
    let g = launch(home.path(), &provider).await;
    let client = http();
    let active = started(&client, &g, "hold at approval", "busy-head").await;
    let active_path = route(&active);
    let pending = wait(&client, &g, &active_path, "waiting_for_approval").await;
    let base = json!({"session_id":active["session_id"],"input":"queue after approval","queued":false});
    send(
        post(&client, &g, "/v1/runs").json(&base),
        StatusCode::CONFLICT,
    )
    .await;
    for (choice, reason) in [
        ("steer", "unsupported_if_busy"),
        ("interrupt", "unsupported_if_busy"),
        ("typo", "invalid_if_busy"),
    ] {
        let mut input = base.clone();
        input["if_busy"] = json!(choice);
        let error = send(
            post(&client, &g, "/v1/runs")
                .header("Idempotency-Key", "busy-choice")
                .json(&input),
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert_eq!(error["error"]["data"]["reason"], reason);
        let unchanged = send(get(&client, &g, &active_path), StatusCode::OK).await;
        assert_eq!(unchanged["receipt"], pending["receipt"]);
        assert_eq!(unchanged["pending_controls"], pending["pending_controls"]);
    }
    let mut input = base;
    input["if_busy"] = json!("queue");
    let queued = send(
        post(&client, &g, "/v1/runs")
            .header("Idempotency-Key", "busy-choice")
            .json(&input),
        StatusCode::ACCEPTED,
    )
    .await;
    let replay = post(&client, &g, "/v1/runs")
        .header("Idempotency-Key", "busy-choice")
        .json(&input)
        .send()
        .await
        .unwrap();
    assert_eq!(replay.headers()["idempotency-replayed"], "true");
    assert_eq!(replay.json::<Value>().await.unwrap(), queued);
    input.as_object_mut().unwrap().remove("if_busy");
    input["queued"] = json!(true);
    send(
        post(&client, &g, "/v1/runs")
            .header("Idempotency-Key", "busy-choice")
            .json(&input),
        StatusCode::CONFLICT,
    )
    .await;
    let queued_path = route(&queued);
    wait(&client, &g, &queued_path, "queued").await;
    send(
        post(&client, &g, &format!("{queued_path}/stop")),
        StatusCode::OK,
    )
    .await;
    wait(&client, &g, &queued_path, "cancelled").await;
    assert_eq!(
        send(get(&client, &g, &active_path), StatusCode::OK).await["status"],
        "waiting_for_approval"
    );
    let capabilities = send(get(&client, &g, "/v1/capabilities"), StatusCode::OK).await;
    assert_eq!(capabilities["run_queue"], true);
    assert_eq!(capabilities["features"]["run_if_busy"], false);
    assert_eq!(capabilities["features"]["run_cancel"], false);
    assert_eq!(capabilities["features"]["run_steer"], false);
    assert_eq!(provider.requests.load(Ordering::Relaxed), 1);
    g.shutdown().await.unwrap();
}
