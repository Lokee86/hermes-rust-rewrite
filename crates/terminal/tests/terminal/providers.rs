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
