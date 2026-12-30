use super::*;

async fn start_clarification(root: &Path, url: &str) -> Result<(String, Value)> {
    // Only the supported HTTP API may create an API-run admission. Ordinary CLI
    // chats keep their own source and never forge an API session or input ID.
    invoke(binary(root, url).args(["sessions", "--json"]), None).await?;
    let gateway = owner::discover(root)
        .await?
        .context("Missing native gateway")?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(LIMIT)
        .build()?;
    let response = client
        .post(format!("{}/v1/runs", gateway.api_base_url()))
        .bearer_auth(gateway.local_token().await?)
        .header("Idempotency-Key", uuid::Uuid::new_v4().to_string())
        .json(&json!({"input":"ask color"}))
        .send()
        .await?;
    let status = response.status();
    let body = response.text().await?;
    ensure!(
        status == reqwest::StatusCode::ACCEPTED,
        "API run refused: {status}: {body}"
    );
    let run: Value = serde_json::from_str(&body)?;
    let session = run["session_id"]
        .as_str()
        .context("API run missing session")?
        .to_owned();
    let pending = timeout(LIMIT, async {
        loop {
            let value = read_clarification_pending(root, url, &session).await?;
            if value["questions"]
                .as_array()
                .is_some_and(|questions| !questions.is_empty())
            {
                return anyhow::Ok(value);
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    })
    .await??;
    Ok((session, checked_clarification(pending)?))
}

async fn read_clarification_pending(root: &Path, url: &str, session: &str) -> Result<Value> {
    let (output, _) = invoke(
        binary(root, url).args(["--session", session, "pending", "--json"]),
        None,
    )
    .await?;
    let pending: Value = serde_json::from_str(&output)?;
    ensure!(pending["session_id"] == session, "Wrong session: {pending}");
    Ok(pending)
}

async fn clarification_pending(root: &Path, url: &str, session: &str) -> Result<Value> {
    checked_clarification(read_clarification_pending(root, url, session).await?)
}

fn checked_clarification(pending: Value) -> Result<Value> {
    ensure!(
        pending["approvals"].as_array().is_some_and(Vec::is_empty),
        "Clarification unexpectedly became an approval: {pending}"
    );
    let questions = pending["questions"]
        .as_array()
        .context("Missing questions")?;
    ensure!(
        questions.len() == 1,
        "Expected one pending question: {pending}"
    );
    ensure!(
        questions[0]["question"] == "Which color should Mercury use?",
        "Wrong clarification: {pending}"
    );
    ensure!(
        questions[0]["choices"] == json!(["blue", "green"]),
        "Offered choices were changed: {pending}"
    );
    Ok(questions[0].clone())
}

fn clarification_answer(
    root: &Path,
    url: &str,
    session: &str,
    request: &str,
    generation: u64,
    answer: &str,
) -> Command {
    let mut command = binary(root, url);
    command.args([
        "--session",
        session,
        "respond",
        "--prompt-id",
        request,
        "--generation",
        &generation.to_string(),
        "--answer",
        answer,
        "--json",
    ]);
    command
}

async fn rejects_clarification(command: &mut Command, expected: &str) -> Result<()> {
    let output = timeout(LIMIT, command.output()).await??;
    let diagnostic = String::from_utf8(output.stderr)?;
    ensure!(
        !output.status.success(),
        "Invalid clarification response was accepted"
    );
    ensure!(
        diagnostic.contains(expected),
        "Missing {expected:?} refusal: {diagnostic}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clarification_is_scoped_fenced_and_recoverable() -> Result<()> {
    let home = tempfile::tempdir()?;
    let root = home.path();
    let url = fixture().await?;
    mercury_engine::settings::ProfileSettings::update(
        &mercury_library::Library::open(root)?,
        json!({"memory_provider":"off","approval_timeout":180})
            .as_object()
            .unwrap(),
    )?;
    let result = async {
        let (first, first_request) = start_clarification(root, &url).await?;
        let (second, second_request) = start_clarification(root, &url).await?;
        ensure!(first != second, "Distinct questions shared a session");
        let first_id = first_request["request_id"]
            .as_str()
            .context("Missing first request ID")?;
        let first_generation = first_request["execution_generation"]
            .as_u64()
            .context("Missing first generation")?;
        let second_id = second_request["request_id"]
            .as_str()
            .context("Missing second request ID")?;
        let second_generation = second_request["execution_generation"]
            .as_u64()
            .context("Missing second generation")?;
        ensure!(
            first_id != second_id,
            "Distinct sessions shared a request identity"
        );

        rejects_clarification(
            &mut clarification_answer(root, &url, &first, first_id, first_generation + 1, "blue"),
            "generation",
        )
        .await?;
        ensure!(
            clarification_pending(root, &url, &first).await? == first_request,
            "Stale-generation response changed the waiting question"
        );

        rejects_clarification(
            &mut clarification_answer(root, &url, &second, first_id, first_generation, "blue"),
            "pending",
        )
        .await?;
        ensure!(
            clarification_pending(root, &url, &second).await? == second_request,
            "Cross-session response changed the other question"
        );

        let watch = timeout(
            LIMIT,
            binary(root, &url)
                .args(["--session", &first, "follow"])
                .output(),
        )
        .await??;
        ensure!(
            !watch.status.success() && String::from_utf8(watch.stderr)?.contains("pending"),
            "A fresh follower should report the unanswered request"
        );
        ensure!(
            clarification_pending(root, &url, &first).await? == first_request,
            "Detaching a follower lost the pending clarification"
        );

        let (acknowledgment, _) = invoke(
            &mut clarification_answer(root, &url, &first, first_id, first_generation, "blue"),
            None,
        )
        .await?;
        ensure!(
            serde_json::from_str::<Value>(&acknowledgment)?["status"] == "resolved",
            "Clarification was not resolved: {acknowledgment}"
        );
        let (transcript, _) = invoke(
            binary(root, &url).args(["--session", &first, "follow"]),
            None,
        )
        .await?;
        ensure!(
            transcript.contains("Hello clarified blue"),
            "Answer did not reach the model: {transcript}"
        );
        rejects_clarification(
            &mut clarification_answer(root, &url, &first, first_id, first_generation, "green"),
            "pending",
        )
        .await?;
        ensure!(
            clarification_pending(root, &url, &second).await? == second_request,
            "Answering one question settled another session"
        );

        invoke(
            &mut clarification_answer(root, &url, &second, second_id, second_generation, "green"),
            None,
        )
        .await?;
        let (transcript, _) = invoke(
            binary(root, &url).args(["--session", &second, "follow"]),
            None,
        )
        .await?;
        ensure!(
            transcript.contains("Hello clarified green"),
            "Second answer did not stay scoped: {transcript}"
        );
        let (pending, _) = invoke(
            binary(root, &url).args(["--session", &second, "pending", "--json"]),
            None,
        )
        .await?;
        ensure!(
            serde_json::from_str::<Value>(&pending)?["questions"]
                .as_array()
                .is_some_and(Vec::is_empty),
            "Resolved question remained pending: {pending}"
        );
        anyhow::Ok(())
    }
    .await;
    stop(root).await?;
    result
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_cli_clarification_keeps_the_native_source_policy() -> Result<()> {
    let home = tempfile::tempdir()?;
    let root = home.path();
    let url = fixture().await?;
    let result = async {
        let (_, diagnostic) = invoke(binary(root, &url).args(["chat", "ask color"]), None).await?;
        let session = session_id(&diagnostic)?;
        let pending = read_clarification_pending(root, &url, session).await?;
        ensure!(
            pending["questions"].as_array().is_some_and(Vec::is_empty),
            "An ordinary CLI turn gained an unauthorized clarification wait: {pending}"
        );
        anyhow::Ok(())
    }
    .await;
    stop(root).await?;
    result
}
