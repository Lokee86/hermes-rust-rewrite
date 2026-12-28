//! Isolated real-terminal workflows against a loopback model.
use super::*;
use std::sync::{Arc, Mutex, mpsc};

struct Tui {
    child: Box<dyn portable_pty::Child + Send + Sync>,
    input: Box<dyn Write + Send>,
    output: mpsc::Receiver<Vec<u8>>,
    parser: vt100::Parser,
}

impl Tui {
    fn start(root: &Path, url: &str) -> Result<Self> {
        let pair = native_pty_system().openpty(PtySize {
            rows: 30,
            cols: 100,
            ..Default::default()
        })?;
        let mut command = CommandBuilder::new(EXE);
        command.env_clear();
        command.cwd(root);
        for (name, value) in [
            ("PATH", std::env::var("PATH").unwrap_or_default()),
            ("HOME", root.display().to_string()),
            ("TERM", "xterm-256color".into()),
            ("MERCURY_DATA_DIR", root.display().to_string()),
            ("MERCURY_BASE_URL", url.into()),
            ("MERCURY_MODEL", "fixture-model".into()),
            ("NO_PROXY", "127.0.0.1".into()),
        ] {
            command.env(name, value);
        }
        command.arg("--data-dir");
        command.arg(root);
        if url.ends_with("/messages") {
            command.env("MERCURY_API_KEY", "fixture-only");
            for arg in ["--provider", "configured", "--model", "claude-fixture"] {
                command.arg(arg);
            }
        }
        command.arg("tui");
        let child = pair.slave.spawn_command(command)?;
        drop(pair.slave);
        let input = pair.master.take_writer()?;
        let mut reader = pair.master.try_clone_reader()?;
        let (sender, output) = mpsc::channel();
        std::thread::spawn(move || {
            let mut buffer = [0; 8192];
            while let Ok(size) = reader.read(&mut buffer) {
                if size == 0 || sender.send(buffer[..size].to_vec()).is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            child,
            input,
            output,
            parser: vt100::Parser::new(30, 100, 0),
        })
    }

    fn send(&mut self, keys: &str) -> Result<()> {
        self.input.write_all(keys.as_bytes())?;
        self.input.flush()?;
        Ok(())
    }

    fn until(&mut self, description: &str, matches: impl Fn(&vt100::Screen) -> bool) -> Result<()> {
        let deadline = Instant::now() + LIMIT;
        loop {
            if matches(self.parser.screen()) {
                return Ok(());
            }
            ensure!(
                Instant::now() < deadline,
                "Timed out waiting for {description}. Screen:\n{}",
                self.parser.screen().contents()
            );
            match self.output.recv_timeout(Duration::from_millis(100)) {
                Ok(bytes) => self.parser.process(&bytes),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(error) => anyhow::bail!(
                    "Terminal closed while waiting for {description}: {error}. Screen:\n{}",
                    self.parser.screen().contents()
                ),
            }
        }
    }

    fn text(&mut self, expected: &str) -> Result<()> {
        self.until(expected, |screen| {
            screen.alternate_screen() && screen.contents().contains(expected)
        })
    }

    fn selected(&self, label: &str) -> Result<bool> {
        let letters: Vec<_> = label.chars().collect();
        for row in 0..30 {
            for col in 0..(100 - letters.len() as u16) {
                if letters.iter().enumerate().all(|(offset, letter)| {
                    self.parser
                        .screen()
                        .cell(row, col + offset as u16)
                        .is_some_and(|cell| cell.contents() == letter.to_string())
                }) {
                    return Ok(self.parser.screen().cell(row, col).unwrap().inverse());
                }
            }
        }
        anyhow::bail!(
            "Missing button {label:?}:\n{}",
            self.parser.screen().contents()
        )
    }

    fn quit(&mut self) -> Result<()> {
        self.send("\x11")?;
        self.until("alternate-screen restoration", |screen| {
            !screen.alternate_screen()
        })?;
        let deadline = Instant::now() + LIMIT;
        loop {
            if let Some(status) = self.child.try_wait()? {
                ensure!(status.success(), "TUI exited {status:?}");
                return Ok(());
            }
            ensure!(Instant::now() < deadline, "TUI did not exit after Ctrl+Q");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Tui {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

async fn tracked_fixture(seen: Arc<Mutex<Vec<Value>>>) -> Result<String> {
    let socket = TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/v1", socket.local_addr()?);
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move |Json(request): Json<Value>| {
            let seen = seen.clone();
            async move {
                seen.lock().unwrap().push(request.clone());
                model(Json(request)).await
            }
        }),
    );
    tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
    Ok(url)
}

fn last_tool_result(seen: &Arc<Mutex<Vec<Value>>>) -> Result<String> {
    let requests = seen.lock().unwrap();
    requests
        .iter()
        .rev()
        .filter_map(|request| request["messages"].as_array()?.last())
        .find(|message| message["role"] == "tool" && message["tool_call_id"] == "clock_call")
        .and_then(|message| message["content"].as_str())
        .map(str::to_owned)
        .context("Mock model did not receive a clock tool result")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_defaults_to_deny_then_deliberate_once_and_next_chat_work() -> Result<()> {
    let home = tempfile::tempdir()?;
    let root = home.path().to_owned();
    mercury_engine::settings::ProfileSettings::update(
        &mercury_library::Library::open(&root)?,
        json!({"approval_mode":"manual","clock_tools":true,"memory_provider":"off"})
            .as_object()
            .unwrap(),
    )?;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let url = tracked_fixture(seen.clone()).await?;
    let result = tokio::task::spawn_blocking(move || -> Result<()> {
        let mut tui = Tui::start(&root, &url)?;
        tui.text("Mercury v")?;
        tui.send("check time\r")?;
        tui.text("Approval needed")?;
        tui.text("get_current_time")?;
        tui.text("Enter sends")?;
        ensure!(
            tui.selected("Deny")?,
            "Deny must be the visible safe default"
        );
        ensure!(
            !tui.selected("Approve once")?,
            "Approval must require deliberate selection"
        );
        ensure!(
            last_tool_result(&seen).is_err(),
            "Tool ran before an explicit decision"
        );
        tui.send("\x1b[C")?;
        tui.until("selection before dismissal", |screen| {
            (0..30).any(|row| {
                (0..99).any(|col| {
                    screen
                        .cell(row, col)
                        .is_some_and(|cell| cell.contents() == "A" && cell.inverse())
                })
            })
        })?;
        tui.send("\x1b")?;
        tui.text("F2 to review")?;
        tui.send("\x1bOQ")?;
        tui.text("Approval needed")?;
        tui.text("Enter sends")?;
        ensure!(
            tui.selected("Deny")?,
            "Dismissing a request changed its default"
        );
        tui.send("\r")?;
        tui.until("denied turn completion", |screen| {
            let text = screen.contents();
            text.contains("Hello clock")
                && text.contains("Ready")
                && !text.contains("Approval needed")
        })?;
        let denied = last_tool_result(&seen)?;
        ensure!(
            denied.to_lowercase().contains("denied"),
            "Default choice did not deny the tool: {denied}"
        );
        tui.send("check time\r")?;
        tui.text("Approval needed")?;
        tui.text("Enter sends")?;
        ensure!(
            tui.selected("Deny")?,
            "New request inherited an old approval selection"
        );
        tui.send("\x1b[C")?;
        tui.until("deliberately selected approve-once", |screen| {
            for row in 0..30 {
                for col in 0..99 {
                    if screen
                        .cell(row, col)
                        .is_some_and(|cell| cell.contents() == "A" && cell.inverse())
                    {
                        return true;
                    }
                }
            }
            false
        })?;
        ensure!(
            tui.selected("Approve once")?,
            "Right arrow did not select approve-once"
        );
        tui.send("\r")?;
        tui.until("approved turn completion", |screen| {
            let text = screen.contents();
            text.contains("Hello clock")
                && text.contains("Ready")
                && !text.contains("Approval needed")
        })?;
        let approved = last_tool_result(&seen)?;
        ensure!(
            !approved.to_lowercase().contains("denied") && approved != denied,
            "Approve-once did not execute the clock tool: {approved}"
        );
        tui.send("from terminal\r")?;
        tui.text("Hello terminal")?;
        tui.quit()
    })
    .await;
    stop(home.path()).await?;
    result?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyboard_help_draft_navigation_and_exit_restore_the_terminal() -> Result<()> {
    let home = tempfile::tempdir()?;
    let root = home.path().to_owned();
    let url = fixture().await?;
    let result = tokio::task::spawn_blocking(move || -> Result<()> {
        let mut tui = Tui::start(&root, &url)?;
        tui.text("Mercury v")?;
        tui.send("from termXinal\x01\x05\x1b[D\x1b[D\x1b[D\x1b[D\x7f")?;
        tui.text("from terminal")?;
        tui.send("\x1bOP")?;
        tui.text("keyboard guide")?;
        tui.text("Move through your draft")?;
        tui.send("z")?;
        tui.until("help dismissal with draft preserved", |screen| {
            let text = screen.contents();
            text.contains("from terminal") && !text.contains("keyboard guide")
        })?;
        tui.send("\r")?;
        tui.until("normal reply completion", |screen| {
            let text = screen.contents();
            text.contains("Hello terminal") && text.contains("Ready")
        })?;
        tui.send("\x0e")?;
        tui.text("Mercury v")?;
        tui.send("\x1b[200~first\nsecond\x1b[201~")?;
        tui.text("second")?;
        tui.send("\x1b[A\x01A")?;
        tui.text("Afirst")?;
        tui.send("\x1b[B\x05\x17")?;
        tui.until("multiline word deletion", |screen| {
            let text = screen.contents();
            text.contains("Afirst") && !text.contains("second")
        })?;
        tui.quit()
    })
    .await;
    stop(home.path()).await?;
    result?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_messages_stream_reaches_the_terminal() -> Result<()> {
    let home = tempfile::tempdir()?;
    let root = home.path().to_owned();
    let url = super::providers::messages_fixture().await?;
    let result = tokio::task::spawn_blocking(move || -> Result<()> {
        let mut tui = Tui::start(&root, &url)?;
        tui.text("Mercury v")?;
        tui.send("check provider\r")?;
        tui.until("complete Messages response", |screen| {
            let text = screen.contents();
            text.contains("Hello 🌏") && text.contains("Ready")
        })?;
        tui.quit()
    })
    .await;
    stop(home.path()).await?;
    result?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attachment_clear_and_rewind_restore_editable_text() -> Result<()> {
    let home = tempfile::tempdir()?;
    let root = home.path().to_owned();
    let url = fixture().await?;
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/icon.png"),
        root.join("test image.png"),
    )?;
    let result = tokio::task::spawn_blocking(move || -> Result<()> {
        let mut tui = Tui::start(&root, &url)?;
        tui.text("Connected to Mercury")?;
        for (keys, expected) in [
            ("/image test image.png\r", "Attached test image.png"),
            ("/image clear\r", "Cleared pending images"),
            ("from terminal\r", "Hello terminal"),
            ("/rewind\r", "1  from terminal"),
        ] {
            tui.send(keys)?;
            tui.until(expected, |screen| {
                let text = screen.contents();
                text.contains(expected) && text.contains("Ready")
            })?;
        }
        tui.send("/rewind 1\r")?;
        tui.until("rewound draft", |screen| {
            let text = screen.contents();
            text.contains("❯ from terminal") && !text.contains("Hello terminal")
        })?;
        tui.send("\x15from pipe\r")?;
        tui.text("Hello pipe")?;
        tui.quit()
    })
    .await;
    stop(home.path()).await?;
    result?
}
