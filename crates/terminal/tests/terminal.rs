//! Exercise the real native owner with a loopback model and an isolated store.
use anyhow::{Context, Result, ensure};
use axum::{Json, Router, http::header, routing::post};
use mercury_gateway::owner;
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    path::Path,
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::{io::AsyncWriteExt, net::TcpListener, process::Command, time::timeout};

const EXE: &str = env!("CARGO_BIN_EXE_mercury-cli");
const LIMIT: Duration = Duration::from_secs(45);

async fn model(Json(request): Json<Value>) -> ([(header::HeaderName, &'static str); 1], String) {
    let messages = request["messages"].as_array().unwrap();
    let last = messages.last().unwrap();
    let text = last["content"].as_str().unwrap();
    // The gateway asks a separate question to decide whether a goal is done.
    // A normal chat reply here would keep the goal running for all 20 turns.
    if let Some(payload) = text.strip_prefix("Evaluate this session goal.\n") {
        let goal: Value = serde_json::from_str(payload).unwrap();
        let met: Vec<_> = goal["criteria"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| json!({"criterion":item["criterion"],"evidence":"Hello goal result"}))
            .collect();
        let verdict = json!({"verdict":"complete","revision":goal["revision"],"met":met,"reason":"Fixture objective met"});
        let frame = json!({"choices":[{"index":0,"delta":{"content":verdict.to_string()},"finish_reason":"stop"}]});
        return (
            [(header::CONTENT_TYPE, "text/event-stream")],
            format!("data: {frame}\n\ndata: [DONE]\n\n"),
        );
    }
    if text == "simulate provider error" {
        let frame = json!({"error":{"message":"fixture rejected"}});
        return (
            [(header::CONTENT_TYPE, "text/event-stream")],
            format!("data: {frame}\n\n"),
        );
    }
    if text == "stop without text" {
        let frame = json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]});
        return (
            [(header::CONTENT_TYPE, "text/event-stream")],
            format!("data: {frame}\n\ndata: [DONE]\n\n"),
        );
    }
    if matches!(text, "check time" | "ask color") {
        let tool = if text == "ask color" {
            let args =
                json!({"question":"Which color should Mercury use?","choices":["blue","green"]});
            json!({"index":0, "id":"clarification_call", "function":{"name":"clarify", "arguments":args.to_string()}})
        } else {
            json!({"index":0,"id":"clock_call","function":{"name":"get_current_time","arguments":"{}"}})
        };
        let frame = json!({"choices":[{"index":0,"delta":{"tool_calls":[tool]},"finish_reason":"tool_calls"}]});
        return (
            [(header::CONTENT_TYPE, "text/event-stream")],
            format!("data: {frame}\n\ndata: [DONE]\n\n"),
        );
    }
    let response = match text {
        _ if last["role"] == "tool" && last["tool_call_id"] == "clarification_call" => {
            let result: Value = serde_json::from_str(text).unwrap();
            match result["answer"].as_str() {
                Some("blue") => "clarified blue",
                Some("green") => "clarified green",
                _ => "unexpected answer",
            }
        }
        _ if last["role"] == "tool" && last["tool_call_id"] == "clock_call" => "clock",
        "from pipe" => "pipe",
        "from\npipe" => "joined",
        "from terminal" => "terminal",
        _ if text.contains("fixture objective") => "goal result",
        "follow up"
            if messages
                .iter()
                .any(|m| m["role"] == "user" && m["content"] == "from pipe") =>
        {
            "continued"
        }
        _ => "unexpected",
    };
    let mut body = String::new();
    for (chunk, finish) in [("Hello ", None), (response, Some("stop"))] {
        let frame =
            json!({"choices":[{"index":0, "delta":{"content":chunk}, "finish_reason":finish}]});
        body.push_str(&format!("data: {frame}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    ([(header::CONTENT_TYPE, "text/event-stream")], body)
}

async fn fixture() -> Result<String> {
    let socket = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/v1", socket.local_addr()?);
    let app = Router::new().route("/v1/chat/completions", post(model));
    tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
    Ok(url)
}

fn fixture_env(root: &Path) -> Vec<(&'static str, std::ffi::OsString)> {
    let env = vec![
        ("HOME", root.as_os_str().to_owned()),
        ("PATH", std::env::var_os("PATH").unwrap_or_default()),
    ];
    #[cfg(windows)]
    {
        // Winsock needs SystemRoot. Keep profile and temporary files inside the fixture.
        let mut env = env;
        env.push((
            "SystemRoot",
            std::env::var_os("SystemRoot").expect("Windows system root"),
        ));
        for key in ["USERPROFILE", "TEMP", "TMP", "APPDATA", "LOCALAPPDATA"] {
            env.push((key, root.as_os_str().to_owned()));
        }
        env
    }
    #[cfg(not(windows))]
    env
}

fn binary(root: &Path, url: &str) -> Command {
    let mut cmd = Command::new(EXE);
    cmd.kill_on_drop(true)
        // Only tests that supply a pipe should add stdin to the prompt.
        .stdin(Stdio::null())
        .current_dir(root)
        .env_clear()
        .envs(fixture_env(root))
        .env("MERCURY_DATA_DIR", root)
        .env("MERCURY_BASE_URL", url)
        .env("MERCURY_MODEL", "fixture-model")
        .env("NO_PROXY", "127.0.0.1")
        .arg("--data-dir")
        .arg(root);
    cmd
}

async fn stop(root: &Path) -> Result<()> {
    if let Some(connection) = owner::discover(root).await? {
        connection.stop().await?;
    }
    Ok(())
}

async fn invoke(cmd: &mut Command, input: Option<&str>) -> Result<(String, String)> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(text) = input {
        child
            .stdin
            .take()
            .unwrap()
            .write_all(text.as_bytes())
            .await?;
    }
    let output = timeout(LIMIT, child.wait_with_output()).await??;
    let stderr = String::from_utf8(output.stderr)?;
    ensure!(
        output.status.success(),
        "Mercury exited {}: {stderr}",
        output.status
    );
    Ok((String::from_utf8(output.stdout)?, stderr))
}

#[tokio::test]
async fn human_worktree_plans_show_the_repository_and_read_only_guarantee() -> Result<()> {
    let home = tempfile::tempdir()?;
    let root = home.path();
    ensure!(
        Command::new("git")
            .current_dir(root)
            .args(["init", "--quiet"])
            .status()
            .await?
            .success()
    );
    let (text, _) = invoke(
        binary(root, "http://127.0.0.1:1/v1").args(["worktree", "prune", "--dry-run"]),
        None,
    )
    .await?;
    ensure!(
        text.contains("Repository: ")
            && text.contains("Read-only prune plan")
            && text.contains("No reclaim candidates verified."),
        "{text}"
    );
    Ok(())
}

#[tokio::test]
async fn help_and_version_are_available_offline() -> Result<()> {
    let root = tempfile::tempdir()?;
    let (licenses, _) = invoke(Command::new(EXE).arg("--licenses"), None).await?;
    let expected = [
        include_str!("../../../LICENSE"),
        include_str!("../../../LICENSE-UPSTREAM-AGENT"),
        include_str!("../../../RELIQUARY-NOTICE"),
    ];
    ensure!(
        licenses.starts_with(&format!("{}\n", expected.join("\n"))),
        "incomplete license output"
    );
    for arg in ["--help", "--version", "version"] {
        let (text, _) = invoke(binary(root.path(), "http://127.0.0.1:1/v1").arg(arg), None).await?;
        ensure!(text.to_lowercase().contains("mercury"), "{text}");
    }
    for (shell, marker) in [
        ("bash", "compgen"),
        ("zsh", "#compdef"),
        ("fish", "complete -c mercury-cli -l profile"),
    ] {
        let (text, _) = invoke(
            binary(root.path(), "http://127.0.0.1:1/v1").args(["completion", shell]),
            None,
        )
        .await?;
        ensure!(
            text.contains(marker)
                && text.contains("mercury-cli")
                && text.contains("sessions")
                && text.contains("gateway"),
            "{shell}"
        );
    }
    ensure!(owner::discover(root.path()).await?.is_none());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interactive_chat_restores_the_terminal() -> Result<()> {
    let home = tempfile::tempdir()?;
    let url = fixture().await?;
    let root = home.path().to_owned();
    let result = tokio::task::spawn_blocking(move || {
        setup_pty(&root, false)?;
        setup_pty(&root, true)?;
        chat_pty(&root, &url, true, false)?;
        chat_pty(&root, &url, false, false)?;
        chat_pty(&root, &url, false, true)
    })
    .await;
    stop(home.path()).await?;
    result?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interactive_reply_survives_owner_restart_and_resume() -> Result<()> {
    let home = tempfile::tempdir()?;
    let root = home.path();
    let url = fixture().await?;
    let result = async {
        let chat_root = root.to_owned();
        let chat_url = url.clone();
        tokio::task::spawn_blocking(move || {
            exercise_tui(
                &chat_root,
                &chat_url,
                &["chat"],
                None,
                &[
                    ("Type a message", "stop without text\r"),
                    ("before returning a usable answer", "from terminal\r"),
                    ("☿ Hello terminal", "\x11"),
                ],
            )
        })
        .await??;
        stop(root).await?;

        let resume_root = root.to_owned();
        tokio::task::spawn_blocking(move || {
            exercise_tui(
                &resume_root,
                &url,
                &["--resume", "latest", "chat"],
                None,
                &[("☿ Hello terminal", "\x11")],
            )
        })
        .await?
    }
    .await;
    stop(root).await?;
    result
}

// Windows ConPTY requests the initial cursor position before rendering.
fn answer_cursor_query(bytes: &[u8], input: &mut impl Write) -> Result<()> {
    if bytes.windows(4).any(|window| window == b"\x1b[6n") {
        input.write_all(b"\x1b[1;1R")?;
        input.flush()?;
    }
    Ok(())
}

fn chat_pty(root: &Path, url: &str, bare: bool, seed: bool) -> Result<()> {
    let args: &[&str] = match (bare, seed) {
        (true, _) => &[],
        (false, true) => &["chat", "-q", "from pipe"],
        (false, false) => &["chat"],
    };
    exercise_tui(
        root,
        url,
        args,
        None,
        &[
            (if seed { "Hello pipe" } else { "❯" }, "/model\r"),
            ("fixture-model (openai-compatible)", "/timestamps on\r"),
            ("timestamps (UTC) on", "/insights 7\r"),
            ("days                 7", "from terminal\r"),
            // Title edits require a stable revision. A goal can advance the
            // revision after its first reply while the judge is still working.
            ("Hello terminal", "/title MercuryFixture\r"),
            ("Title set to MercuryFixture", "/goal fixture objective\r"),
            ("Hello goal result", "\x11"),
        ],
    )
}

#[path = "terminal/plugins.rs"]
mod plugins;

// ConPTY can consume the alternate-buffer switch and forward only painted
// cells. Require the full-screen composer and status bar at the bottom of
// every viewport, plus the actual buffer switch where it is observable.
fn tui_screen_visible(screen: &vt100::Screen, conpty: bool) -> bool {
    if !screen.alternate_screen() && !conpty {
        return false;
    }
    let (height, width) = screen.size();
    let mut bottom = screen
        .rows(0, width)
        .skip(usize::from(height.saturating_sub(2)));
    bottom.next().is_some_and(|row| row.starts_with("❯ "))
        && bottom.next().is_some_and(|row| row.starts_with("─ "))
}

#[test]
fn windows_repaint_needs_both_controls_in_their_screen_rows() {
    let mut vt = vt100::Parser::new(28, 94, 0);
    let prompt = "❯ Type a message or / for commands";
    let bar = "─ ☿ Ready";
    vt.process(format!("{prompt}\r\n{bar}").as_bytes());
    assert!(!tui_screen_visible(vt.screen(), true));
    vt.process(format!("\x1b[27;1H{prompt}").as_bytes());
    assert!(!tui_screen_visible(vt.screen(), true));
    vt.process(format!("\x1b[28;1H{bar}").as_bytes());
    assert!(tui_screen_visible(vt.screen(), true));
    assert!(!tui_screen_visible(vt.screen(), false));
    vt.process("\x1b[27;1H\x1b[2K❯ /fixture-gre".as_bytes());
    assert!(tui_screen_visible(vt.screen(), true));
    vt.process(b"\x1b[?1049h");
    assert!(!tui_screen_visible(vt.screen(), false));
    vt.process(format!("\x1b[27;1H{prompt}\x1b[28;1H{bar}").as_bytes());
    assert!(tui_screen_visible(vt.screen(), false));
    vt.process(b"\x1b[?1049l");
    assert!(!tui_screen_visible(vt.screen(), false));
}

fn exercise_tui(
    root: &Path,
    url: &str,
    args: &[&str],
    host: Option<&Path>,
    steps: &[(&str, &str)],
) -> Result<()> {
    let pair = native_pty_system().openpty(PtySize {
        rows: 28,
        cols: 94,
        ..Default::default()
    })?;
    let mut cmd = CommandBuilder::new(EXE);
    cmd.env_clear();
    cmd.cwd(root);
    for (key, value) in fixture_env(root) {
        cmd.env(key, value);
    }
    if let Some(host) = host {
        cmd.env("MERCURY_PYTHON_HOST", host);
    }
    cmd.env("TERM", "xterm-256color");
    cmd.env("MERCURY_DATA_DIR", root);
    cmd.env("MERCURY_BASE_URL", url);
    cmd.env("MERCURY_MODEL", "fixture-model");
    cmd.arg("--data-dir");
    cmd.arg(root);
    cmd.args(args);
    let mut child = pair.slave.spawn_command(cmd)?;
    drop(pair.slave);
    let mut input = pair.master.take_writer()?;
    let mut output = pair.master.try_clone_reader()?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = [0; 4096];
        while let Ok(n) = output.read(&mut buf) {
            if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let mut vt = vt100::Parser::new(28, 94, 0);
    let deadline = Instant::now() + LIMIT;
    let result = (|| -> Result<()> {
        for &(expected, keys) in steps {
            loop {
                let bytes = rx
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .with_context(|| {
                        format!(
                            "waiting for {expected:?}, screen: {}",
                            vt.screen().contents()
                        )
                    })?;
                answer_cursor_query(&bytes, &mut input)?;
                vt.process(&bytes);
                // A streamed token can arrive before the terminal receipt. Only send
                // the next command when the UI has finished that turn.
                let frame = vt.screen().contents();
                if tui_screen_visible(vt.screen(), cfg!(windows))
                    && !frame.contains("Esc to interrupt")
                    && frame.to_lowercase().contains(&expected.to_lowercase())
                {
                    input.write_all(keys.as_bytes())?;
                    input.flush()?;
                    break;
                }
            }
        }
        while Instant::now() < deadline {
            if let Some(status) = child.try_wait()? {
                ensure!(status.success(), "terminal exited {status:?}");
                while vt.screen().alternate_screen() {
                    let bytes = rx
                        .recv_timeout(Duration::from_secs(1))
                        .context("Terminal did not restore the original screen")?;
                    vt.process(&bytes);
                }
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        anyhow::bail!("terminal failed to exit")
    })();
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_piped_turn_can_be_listed_and_continued_by_a_new_process() -> Result<()> {
    let home = tempfile::tempdir()?;
    let url = fixture().await?;
    let root = home.path();
    let result = async {
        let (joined, _) = invoke(binary(root, &url).args(["chat", "from"]), Some("pipe")).await?;
        ensure!(joined.trim() == "Hello joined", "{joined}");
        let (answer, diagnostic) =
            invoke(binary(root, &url).arg("chat"), Some("from pipe")).await?;
        ensure!(
            answer.trim() == "Hello pipe",
            "Unexpected stdout: {answer:?}"
        );
        let sid = session_id(&diagnostic)?;
        let (status, _) = invoke(binary(root, &url).args(["status", "--json"]), None).await?;
        ensure!(
            serde_json::from_str::<Value>(&status)?["running"] == true,
            "{status}"
        );
        let (list, _) = invoke(binary(root, &url).arg("sessions"), None).await?;
        ensure!(list.contains(sid), "Session missing in {list:?}");
        std::fs::write(
            root.join("terminal-preferences.json"),
            r#"{"tui":true,"route":["invalid","invalid"]}"#,
        )?;
        let query = root.join("prompt.txt");
        std::fs::write(&query, "follow up")?;
        for args in [
            vec!["--continue", "-q", "follow up"],
            vec![
                "--resume",
                "latest",
                "chat",
                "--query-file",
                query.to_str().unwrap(),
            ],
            vec!["-r", sid, "--query-file", "-"],
        ] {
            let input = if args.last() == Some(&"-") {
                "follow up"
            } else {
                "unrelated input"
            };
            let (reply, log) = invoke(binary(root, &url).args(args), Some(input)).await?;
            ensure!(
                reply.trim() == "Hello continued" && session_id(&log)? == sid,
                "Resume failed {reply:?} {log:?}"
            );
        }
        let (answer, _) = invoke(
            binary(root, &url).args(["--session", sid, "chat", "follow up"]),
            None,
        )
        .await?;
        ensure!(
            answer.trim() == "Hello continued",
            "Conversation context missing: {answer:?}"
        );
        anyhow::Ok(())
    }
    .await;
    stop(root).await?;
    result
}

#[tokio::test]
async fn session_title_resumes_and_export_never_clobbers() -> Result<()> {
    let home = tempfile::tempdir()?;
    let url = fixture().await?;
    let root = home.path();
    let result = async {
        let (_, log) = invoke(binary(root, &url).args(["chat", "from pipe"]), None).await?;
        let sid = session_id(&log)?;
        invoke(
            binary(root, &url).args(["sessions", "rename", sid, "unique title"]),
            None,
        )
        .await?;
        let (answer, log) = invoke(
            binary(root, &url).args(["resume", "unique title", "-q", "follow up"]),
            None,
        )
        .await?;
        ensure!(
            session_id(&log)? == sid && answer.trim() == "Hello continued",
            "{log:?} {answer:?}"
        );
        let (list, _) = invoke(
            binary(root, &url).args(["sessions", "list", "--json"]),
            None,
        )
        .await?;
        let sessions: Value = serde_json::from_str(&list)?;
        ensure!(
            sessions[0]["session_id"] == sid || sessions[0]["id"] == sid,
            "{list}"
        );
        let (html, _) = invoke(
            binary(root, &url).args([
                "sessions",
                "export",
                "--session-id",
                sid,
                "--format",
                "html",
            ]),
            None,
        )
        .await?;
        ensure!(
            html.contains("<pre>") && html.contains("Hello continued"),
            "{html}"
        );
        let (pending, _) =
            invoke(binary(root, &url).args(["--session", sid, "pending"]), None).await?;
        ensure!(
            pending.trim() == "No pending Mercury requests.",
            "{pending}"
        );
        let (saved, _) = invoke(
            binary(root, &url).args(["sessions", "export", "--session-id", sid, "relative.md"]),
            None,
        )
        .await?;
        ensure!(saved.contains("Saved relative.md"), "{saved}");
        ensure!(std::fs::read_to_string(root.join("relative.md"))?.contains("Hello continued"));
        let path = root.join("session.md");
        let args = [
            "sessions",
            "export",
            "--session-id",
            sid,
            "--format",
            "md",
            path.to_str().unwrap(),
        ];
        invoke(binary(root, &url).args(args), None).await?;
        ensure!(std::fs::read_to_string(&path)?.contains("Hello continued"));
        std::fs::write(&path, "keep me")?;
        let output = binary(root, &url).args(args).output().await?;
        ensure!(!output.status.success() && std::fs::read_to_string(&path)? == "keep me");
        anyhow::Ok(())
    }
    .await;
    stop(root).await?;
    result
}

fn session_id(stderr: &str) -> Result<&str> {
    stderr
        .lines()
        .find_map(|line| line.strip_prefix("Session: "))
        .context("Session ID missing on stderr")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_is_explicit_and_bound_to_the_original_generation() -> Result<()> {
    let home = tempfile::tempdir()?;
    let root = home.path();
    let url = fixture().await?;
    mercury_engine::settings::ProfileSettings::update(
        &mercury_library::Library::open(root)?,
        json!({"approval_mode":"manual","clock_tools":true,"memory_provider":"off"})
            .as_object()
            .unwrap(),
    )?;
    let result = async {
        let output = timeout(
            LIMIT,
            binary(root, &url).args(["chat", "check time"]).output(),
        )
        .await??;
        let stdout = String::from_utf8(output.stdout)?;
        let stderr = String::from_utf8(output.stderr)?;
        ensure!(
            !output.status.success() && stderr.contains("pending"),
            "Approval chat exited {}: stdout={stdout:?}; stderr={stderr:?}",
            output.status
        );
        let sid = session_id(&stderr)?;
        let (pending, _) = invoke(
            binary(root, &url).args(["--session", sid, "pending", "--json"]),
            None,
        )
        .await?;
        let (plain, _) =
            invoke(binary(root, &url).args(["--session", sid, "pending"]), None).await?;
        ensure!(
            plain.contains("Approval:") && !plain.contains("No pending"),
            "{plain}"
        );
        let request = &serde_json::from_str::<Value>(&pending)?["approvals"][0];
        ensure!(request["tool_name"] == "get_current_time", "{request}");
        let id = request["prompt_id"].as_str().context("Missing prompt ID")?;
        let generation = request["execution_generation"]
            .as_u64()
            .context("Missing generation")?;
        let respond = |generation: u64| {
            let mut cmd = binary(root, &url);
            cmd.args([
                "--session",
                sid,
                "respond",
                "--prompt-id",
                id,
                "--generation",
                &generation.to_string(),
                "--choice",
                "once",
            ]);
            cmd
        };
        let stale = timeout(LIMIT, respond(generation + 1).output()).await??;
        ensure!(!stale.status.success(), "Stale approval was accepted");
        invoke(&mut respond(generation), None).await?;
        let (follow, _) =
            invoke(binary(root, &url).args(["--session", sid, "follow"]), None).await?;
        ensure!(follow.contains("Hello clock"), "Missing result: {follow:?}");
        let replay = timeout(LIMIT, respond(generation).output()).await??;
        ensure!(!replay.status.success(), "Approval was reusable");
        anyhow::Ok(())
    }
    .await;
    stop(root).await?;
    result
}

#[path = "terminal/clarification.rs"]
mod clarification;

#[tokio::test]
async fn invalid_arguments_and_removed_modes_leave_the_owner_stopped() -> Result<()> {
    let home = tempfile::tempdir()?;
    let root = home.path();
    for args in [
        &["tui"][..],
        &["--tui"],
        &["--profile", "../outside", "chat", "hello"],
        &["--profile", "missing", "chat", "hello"],
        &["chat"],
        &["follow"],
        &["pending"],
        &["respond", "--choice", "once"],
    ] {
        let output = timeout(
            LIMIT,
            binary(root, "http://127.0.0.1:1/v1").args(args).output(),
        )
        .await??;
        ensure!(
            !output.status.success() && !output.stderr.is_empty(),
            "Expected a diagnostic for {args:?}"
        );
        ensure!(
            owner::discover(root).await?.is_none(),
            "Unexpected gateway start for {args:?}"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_failure_does_not_print_a_successful_reply() -> Result<()> {
    let home = tempfile::tempdir()?;
    let root = home.path();
    let url = fixture().await?;
    let result = timeout(
        LIMIT,
        binary(root, &url)
            .args(["chat", "simulate provider error"])
            .output(),
    )
    .await;
    stop(root).await?;
    let output = result??;
    let stderr = String::from_utf8(output.stderr)?;
    ensure!(
        !output.status.success() && output.stdout.is_empty(),
        "Failed model reported success: {stderr}"
    );
    ensure!(
        stderr.contains("fixture rejected"),
        "Missing failure diagnostic: {stderr}"
    );
    Ok(())
}

#[path = "terminal/providers.rs"]
mod providers;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bare_command_accepts_pipes_with_legacy_preferences() -> Result<()> {
    let home = tempfile::tempdir()?;
    let root = home.path();
    std::fs::write(
        root.join("terminal-preferences.json"),
        r#"{"tui":true,"route":null}"#,
    )?;
    let url = fixture().await?;
    let result = invoke(&mut binary(root, &url), Some("from pipe")).await;
    stop(root).await?;
    let (answer, diagnostics) = result?;
    ensure!(answer.trim() == "Hello pipe" && diagnostics.contains("Session:"));
    Ok(())
}

#[tokio::test]
async fn setup_and_update_fail_safely_outside_their_expected_environment() -> Result<()> {
    let home = tempfile::tempdir()?;
    let root = home.path();
    let (status, _) = invoke(binary(root, "http://127.0.0.1:1/v1").arg("status"), None).await?;
    ensure!(
        status.contains("Mercury gateway: stopped") && !status.contains("null"),
        "{status}"
    );
    for cmd in ["setup", "update"] {
        let output = binary(root, "http://127.0.0.1:1/v1")
            .arg(cmd)
            .output()
            .await?;
        ensure!(!output.status.success());
        ensure!(output.stdout.is_empty());
        if cmd == "update" {
            ensure!(
                String::from_utf8_lossy(&output.stderr)
                    .contains("Update requires a Cargo installation")
            );
        }
    }
    ensure!(!root.join("terminal-preferences.json").exists());
    ensure!(owner::discover(root).await?.is_none());
    Ok(())
}

fn setup_pty(root: &Path, save: bool) -> Result<()> {
    let pair = native_pty_system().openpty(PtySize {
        rows: 34,
        cols: 96,
        ..Default::default()
    })?;
    let mut cmd = CommandBuilder::new(EXE);
    cmd.env_clear();
    for (key, value) in fixture_env(root) {
        cmd.env(key, value);
    }
    cmd.env("TERM", "xterm-256color");
    cmd.env("ANTHROPIC_API_KEY", "fixture-private-key");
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
    let deadline = Instant::now() + LIMIT;
    let result = (|| -> Result<()> {
        let mut screen = String::new();
        for (label, reply) in [
            ("Key detected", if save { "\x1b[A\x1b[B\r" } else { "1\r" }),
            ("Save settings", if save { "y\r" } else { "n\r" }),
            (if save { "Ready" } else { "Cancelled" }, ""),
        ] {
            while !screen.contains(label) {
                let chunk = rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))?;
                answer_cursor_query(&chunk, &mut input)?;
                screen.push_str(&String::from_utf8_lossy(&chunk));
            }
            ensure!(!screen.contains("fixture-private-key"));
            ensure!(screen.contains("Mercury") && screen.contains("Setup"));
            input.write_all(reply.as_bytes())?;
            input.flush()?;
        }
        while Instant::now() < deadline {
            if let Some(status) = child.try_wait()? {
                ensure!(status.success());
                let path = root.join("terminal-preferences.json");
                ensure!(path.exists() == save);
                if save {
                    let data: Value = serde_json::from_slice(&std::fs::read(path)?)?;
                    ensure!(data == json!({"route":null}));
                }
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        anyhow::bail!("setup did not exit")
    })();
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn normal_commands_use_the_selected_profile_without_inference() -> Result<()> {
    let home = tempfile::tempdir()?;
    let root = home.path();
    let url = "http://127.0.0.1:1/v1";
    let result = async {
        for name in [
            "sessions", "tools", "skills", "plugins", "mcp", "memory", "profile",
        ] {
            let (json, _) = invoke(binary(root, url).args([name, "list", "--json"]), None).await?;
            ensure!(serde_json::from_str::<Value>(&json)?.is_array(), "{name}");
        }
        let (status, _) = invoke(binary(root, url).arg("status"), None).await?;
        ensure!(
            status.contains("Mercury gateway: running") && status.contains('{'),
            "{status}"
        );
        let (model, _) = invoke(binary(root, url).arg("model"), None).await?;
        ensure!(
            model.contains("Model  ") && !model.contains("Provider configured"),
            "{model}"
        );
        for name in ["cron", "config"] {
            let (plain, _) = invoke(binary(root, url).arg(name), None).await?;
            serde_json::from_str::<Value>(&plain)?;
        }
        let (plain, _) = invoke(binary(root, url).arg("doctor"), None).await?;
        ensure!(plain.contains("Provider configured"), "{plain}");
        for name in [
            "doctor",
            "model",
            "cron",
            "config",
            "insights",
            "usage",
            "debug",
            "curator",
            "connectors",
        ] {
            let (raw, _) = invoke(binary(root, url).args([name, "--json"]), None).await?;
            let data = serde_json::from_str::<Value>(&raw)?;
            ensure!(
                data.is_object() || data.is_array(),
                "Expected structured {name} response"
            );
        }
        let (resumed, _) = invoke(
            binary(root, url).args(["curator", "resume", "--json"]),
            None,
        )
        .await?;
        ensure!(
            serde_json::from_str::<Value>(&resumed)?.is_object(),
            "{resumed}"
        );
        let (json, _) = invoke(binary(root, url).args(["commands", "--json"]), None).await?;
        let commands = serde_json::from_str::<Value>(&json)?;
        for name in [
            "/help",
            "/history",
            "/sessions",
            "/goal",
            "/memory",
            "/model",
            "/quit",
            "/image",
            "/btw",
            "/insights",
        ] {
            ensure!(
                commands
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|c| c["name"] == name),
                "missing {name}"
            );
        }
        anyhow::Ok(())
    }
    .await;
    stop(root).await?;
    result
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oneshot_ignores_unrelated_stdin_and_has_no_session_banner() -> Result<()> {
    let home = tempfile::tempdir()?;
    let url = fixture().await?;
    let result = invoke(
        binary(home.path(), &url).args(["-p", "default", "-m", "fixture-model", "-z", "from pipe"]),
        Some("extra"),
    )
    .await;
    stop(home.path()).await?;
    let (answer, diagnostic) = result?;
    ensure!(
        answer.trim() == "Hello pipe" && !diagnostic.contains("Session:"),
        "{answer} {diagnostic}"
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn closed_listing_pipe_exits_without_a_panic() -> Result<()> {
    let home = tempfile::tempdir()?;
    let (reader, writer) = std::io::pipe()?;
    drop(reader);
    let output = binary(home.path(), "http://127.0.0.1:1/v1")
        .arg("providers")
        .stdout(Stdio::from(writer))
        .stderr(Stdio::piped())
        .spawn()?
        .wait_with_output()
        .await?;
    ensure!(
        output.status.success() && output.stderr.is_empty(),
        "{output:?}"
    );
    Ok(())
}
