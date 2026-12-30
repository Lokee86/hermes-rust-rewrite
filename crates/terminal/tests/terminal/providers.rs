//! Exercise both native Messages and OpenAI-compatible gateway paths offline.
use super::*;

pub(super) async fn messages_fixture() -> Result<String> {
    let socket = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/v1/messages", socket.local_addr()?);
    let app = Router::new().route(
        "/v1/messages",
        post(
            |headers: axum::http::HeaderMap, Json(request): Json<Value>| async move {
                assert_eq!(headers["anthropic-version"], "2023-06-01");
                assert_eq!(headers["x-api-key"], "fixture-only");
                assert_eq!(request["model"], "claude-fixture");
                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    include_str!("../../../engine/src/provider/fixtures/anthropic_text.sse"),
                )
            },
        ),
    );
    tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
    Ok(url)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn configured_profile_switches_protocol_and_model() -> Result<()> {
    let home = tempfile::tempdir()?;
    let root = home.path();
    let url = fixture().await?;
    let messages = messages_fixture().await?;
    let result = async {
        let (answer, _) = invoke(binary(root, &url).arg("chat"), Some("from pipe")).await?;
        ensure!(answer.trim() == "Hello pipe", "{answer}");
        let (answer, diagnostic) = invoke(
            binary(root, &messages)
                .env("MERCURY_API_KEY", "fixture-only")
                .args([
                    "chat",
                    "--provider",
                    "configured",
                    "--model",
                    "claude-fixture",
                    "check provider",
                ]),
            None,
        )
        .await?;
        ensure!(
            answer.trim() == "Hello 🌏" && !diagnostic.contains("fixture-only"),
            "Invalid Messages response"
        );
        anyhow::Ok(())
    }
    .await;
    stop(root).await?;
    result
}

#[tokio::test]
async fn provider_help_and_rejected_selections_never_start_an_owner() -> Result<()> {
    let home = tempfile::tempdir()?;
    let root = home.path();
    let url = "http://127.0.0.1:1/v1";
    let (list, _) = invoke(
        binary(root, url)
            .env("ANTHROPIC_API_KEY", "secret-marker")
            .arg("providers"),
        None,
    )
    .await?;
    ensure!(
        list.contains("ANTHROPIC_API_KEY")
            && !list.contains("secret-marker")
            && list.contains("billing")
    );
    for args in [
        &["chat", "--provider", "anthropic", "--model", "m", "test"][..],
        &["--provider", "openai", "chat", "test"],
        &["--model", "m", "--session", "existing", "chat", "test"],
        &[
            "--provider",
            "configured",
            "--model",
            "m",
            "--session",
            "s",
            "chat",
            "test",
        ],
        &["--provider", "configured", "--model", "m", "sessions"],
    ] {
        let output = binary(root, url)
            .env("MERCURY_API_KEY", "secret-marker")
            .args(args)
            .output()
            .await?;
        ensure!(
            !output.status.success()
                && !String::from_utf8_lossy(&output.stderr).contains("secret-marker"),
            "Unexpected result for {args:?}"
        );
    }
    ensure!(owner::discover(root).await?.is_none());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn setup_discovers_models_and_saves_only_the_selected_endpoint_reference() -> Result<()> {
    let home = tempfile::tempdir()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}/v1", listener.local_addr()?);
    let app=Router::new().route("/v1/models",axum::routing::get(|headers:axum::http::HeaderMap|async move{
        if headers.get("authorization").and_then(|v|v.to_str().ok())!=Some("Bearer fixture-only-secret"){
            return Json(json!({"data":[]}));
        }
        Json(json!({"data":[{"id":"alpha"},{"id":"beta-model"},{"id":"fixture-only-secret"}]}))
    })).route("/v1/chat/completions",post(model));
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let root = home.path().to_owned();
    let url = base.clone();
    tokio::task::spawn_blocking(move || exercise_picker(&root, &url)).await??;
    let prefs = std::fs::read_to_string(home.path().join("terminal-preferences.json"))?;
    let data: Value = serde_json::from_str(&prefs)?;
    ensure!(!prefs.contains("fixture-only-secret") && data["route"][1] == "beta-model");
    ensure!(
        data["route"][0]
            .as_str()
            .is_some_and(|s| s.starts_with("saved:"))
    );
    let result = invoke(
        binary(home.path(), "http://127.0.0.1:1/v1").arg("chat"),
        Some("from pipe"),
    )
    .await;
    stop(home.path()).await?;
    server.abort();
    let (text, stderr) = result?;
    ensure!(text.trim() == "Hello pipe" && !stderr.contains("fixture-only-secret"));
    Ok(())
}

fn exercise_picker(root: &Path, url: &str) -> Result<()> {
    let pair = native_pty_system().openpty(PtySize {
        rows: 20,
        cols: 74,
        ..Default::default()
    })?;
    let mut cmd = CommandBuilder::new(EXE);
    cmd.env_clear();
    for (key, value) in fixture_env(root) {
        cmd.env(key, value);
    }
    cmd.env("NO_COLOR", "1");
    cmd.env("SSH_TTY", "fixture");
    cmd.arg("--data-dir");
    cmd.arg(root);
    cmd.arg("setup");
    let mut child = pair.slave.spawn_command(cmd)?;
    drop(pair.slave);
    let mut input = pair.master.take_writer()?;
    let mut reader = pair.master.try_clone_reader()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = [0; 4096];
        while let Ok(n) = reader.read(&mut bytes) {
            if n == 0 || tx.send(bytes[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let result = (|| -> Result<()> {
        let deadline = Instant::now() + LIMIT;
        let endpoint = format!("{url}\r");
        let mut screen = String::new();
        for (label, reply) in [
            ("Current gateway", "custom\r"),
            ("API base URL  ", endpoint.as_str()),
            ("(hidden)", "fixture-only-secret\r"),
            ("beta-model", "beta\r"),
            ("Save settings", "y\r"),
            ("Update CLI", ""),
        ] {
            while !screen.contains(label) {
                let chunk = rx
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .with_context(|| format!("waiting for {label}"))?;
                answer_cursor_query(&chunk, &mut input)?;
                screen.push_str(&String::from_utf8_lossy(&chunk));
            }
            ensure!(!screen.contains("fixture-only-secret"));
            input.write_all(reply.as_bytes())?;
            input.flush()?;
        }
        ensure!(
            screen.contains("Save this endpoint") && screen.contains("reconfigure this profile")
        );
        ensure!(
            screen.contains("system credential store")
                || screen.contains("owner-only credential files")
        );
        ensure!(!screen.contains("\x1b[1;38;2;255;215;0m"));
        ensure!(
            screen.contains("\x1b[?25h"),
            "setup did not restore the cursor"
        );
        ensure!(screen.contains("API usage may incur charges"));
        ensure!(screen.contains("Short command unavailable"));
        Ok(())
    })();
    if result.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    result?;
    ensure!(status.success());
    Ok(())
}
