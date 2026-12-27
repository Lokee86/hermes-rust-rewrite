//! The test acts as the supervisor: no service installation or platform-specific manager.
use anyhow::{Context, Result, bail};
use axum::{Json, Router, extract::State, http::header, routing::post};
use mercury_engine::db;
use rusqlite::Connection;
use serde_json::{Value, json};
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tempfile::TempDir;
use tokio::{
    net::TcpListener,
    process::{Child, Command},
    sync::Notify,
    time::timeout,
};

const DEADLINE: Duration = Duration::from_secs(45);
const MANAGER: &str = if cfg!(target_os = "macos") {
    "launchd"
} else {
    "systemd"
};
const HELD: &str = "Finish this turn during drain.";
const SAVED: &str = "chat-before-upgrade";

#[tokio::test]
async fn supervised_restart_drains_work_and_notifies_only_the_requesting_chat_once() -> Result<()> {
    let fixture = Fixture::new().await?;
    let owner = fixture.start().await?;
    let session = fixture.submit(&["First chat"]).await?;
    let sibling = fixture.submit(&["Second chat"]).await?;
    assert_ne!(session, sibling);

    // Disconnect after admission so shutdown need not race a client reading the final event.
    let mut chat = fixture
        .command(&["chat"])
        .args(["--session", &sibling, HELD])
        .stdout(Stdio::null())
        .spawn()?;
    timeout(DEADLINE, fixture.gate.started.notified())
        .await
        .context("waiting for admitted work")?;
    timeout(DEADLINE, chat.kill()).await??;
    let operation = fixture.restart(&session).await?;
    let status = fixture.status().await?;
    assert_eq!(status["state"], "draining");
    assert_eq!(status["accepting_work"], false);
    fixture.gate.release.notify_one();
    fixture.exited(owner, false).await?;

    let replacement = fixture.start().await?;
    let other = fixture.resume(&sibling).await?;
    assert!(
        other.get("restart").is_none(),
        "sibling received the notice: {other}"
    );
    assert_eq!(other["messages"][3]["text"], answer(HELD));
    let restored = fixture
        .notice_once(&session, &operation, "completed")
        .await?;
    assert_eq!(restored["messages"][1]["text"], answer("First chat"));
    fixture.drain(replacement).await
}

#[tokio::test]
async fn supervised_restart_preserves_a_version_one_chat() -> Result<()> {
    let fixture = Fixture::new().await?;
    version_one_profile(fixture.home.path())?;
    let owner = fixture.start().await?;
    // Inspect without upgrading on the test side.
    let upgraded =
        db::open_current_read_only(fixture.home.path())?.context("profile not upgraded")?;
    let indexed: String = upgraded.query_row(
        "SELECT body FROM search_messages WHERE conversation = ?1 AND role = 'user'",
        [format!("sessions/{SAVED}")],
        |row| row.get(0),
    )?;
    assert_eq!(indexed, "Old prompt");
    drop(upgraded);
    assert_eq!(
        fixture.submit(&["--session", SAVED, "New prompt"]).await?,
        SAVED
    );
    let operation = fixture.restart(SAVED).await?;
    fixture.exited(owner, false).await?;

    let replacement = fixture.start().await?;
    let restored = fixture.notice_once(SAVED, &operation, "completed").await?;
    let messages = restored["messages"]
        .as_array()
        .context("upgraded transcript")?;
    assert_eq!(messages.len(), 4);
    assert_eq!(messages[0]["text"], "Old prompt");
    assert_eq!(messages[1]["text"], "Old reply");
    assert_eq!(messages[2]["text"], "New prompt");
    assert_eq!(messages[3]["text"], answer("New prompt"));
    fixture.drain(replacement).await
}

#[tokio::test]
async fn failed_replacement_reports_failure_once_after_recovery() -> Result<()> {
    let fixture = Fixture::new().await?;
    let owner = fixture.start().await?;
    let session = fixture.submit(&["Restart here"]).await?;
    let sibling = fixture.submit(&["Unrelated chat"]).await?;
    assert_ne!(session, sibling);
    let operation = fixture.restart(&session).await?;
    fixture.exited(owner, false).await?;

    let held = std::net::TcpListener::bind("127.0.0.1:0")?;
    let address = held.local_addr()?;
    let failed = timeout(DEADLINE, fixture.run(address.port()).output()).await??;
    assert!(!failed.status.success());
    let error = String::from_utf8_lossy(&failed.stderr);
    assert!(
        error.contains(&format!("Could not bind gateway to {address}")),
        "{error}"
    );
    drop(held);
    fixture.assert_unlocked()?;

    let recovered = fixture.start().await?;
    assert!(fixture.resume(&sibling).await?.get("restart").is_none());
    fixture.notice_once(&session, &operation, "failed").await?;
    fixture.drain(recovered).await
}

#[tokio::test]
async fn crashed_supervised_owner_releases_profile_and_relaunches_without_restart_notice()
-> Result<()> {
    let fixture = Fixture::new().await?;
    let mut owner = fixture.start().await?;
    let session = fixture.submit(&["Before crash"]).await?;
    timeout(DEADLINE, owner.kill()).await??;
    fixture.assert_unlocked()?;
    let replacement = fixture.start().await?;
    let restored = fixture.resume(&session).await?;
    assert!(restored.get("restart").is_none());
    assert_eq!(restored["messages"][1]["text"], answer("Before crash"));
    fixture.drain(replacement).await
}

#[derive(Default)]
struct Gate {
    started: Notify,
    release: Notify,
}

fn answer(prompt: &str) -> String {
    format!("Received: {prompt}")
}

async fn model(
    State(gate): State<Arc<Gate>>,
    Json(request): Json<Value>,
) -> ([(header::HeaderName, &'static str); 1], String) {
    let last = request["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(last["role"], "user");
    let prompt = last["content"].as_str().unwrap();
    if prompt == HELD {
        gate.started.notify_one();
        gate.release.notified().await;
    }
    let event =
        json!({"choices":[{"index":0,"delta":{"content":answer(prompt)},"finish_reason":"stop"}]});
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        format!("data: {event}\n\ndata: [DONE]\n\n"),
    )
}

struct Fixture {
    home: TempDir,
    binary: PathBuf,
    base_url: String,
    gate: Arc<Gate>,
}

impl Fixture {
    async fn new() -> Result<Self> {
        let home = tempfile::tempdir()?;
        fs::write(
            home.path().join("agent-settings.json"),
            r#"{"memory_provider":"off","plugin_auto_update":false}"#,
        )?;
        let executable = env::var_os("MERCURY_SERVICE_TEST_BINARY")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_mercury-gateway").into());
        let binary = std::path::absolute(executable)?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let base_url = format!("http://{}/v1", listener.local_addr()?);
        let gate = Arc::new(Gate::default());
        let app = Router::new()
            .route("/v1/chat/completions", post(model))
            .with_state(gate.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Ok(Self {
            home,
            binary,
            base_url,
            gate,
        })
    }

    fn command(&self, verb: &[&str]) -> Command {
        let root = self.home.path();
        let mut command = Command::new(&self.binary);
        command.env_clear();
        for key in [
            "PATH",
            "SYSTEMROOT",
            "WINDIR",
            "LD_LIBRARY_PATH",
            "DYLD_LIBRARY_PATH",
        ] {
            if let Some(value) = env::var_os(key) {
                command.env(key, value);
            }
        }
        for key in [
            "HOME",
            "USERPROFILE",
            "XDG_CACHE_HOME",
            "TMPDIR",
            "TEMP",
            "TMP",
        ] {
            command.env(key, root);
        }
        command
            .current_dir(root)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .env("NO_PROXY", "127.0.0.1")
            .env("no_proxy", "127.0.0.1")
            .env("MERCURY_BASE_URL", &self.base_url)
            .env("MERCURY_MODEL", "fixture-model")
            .arg("gateway")
            .args(verb)
            .arg("--data-dir")
            .arg(root);
        command
    }

    fn run(&self, port: u16) -> Command {
        self.command(&["run", "--supervised", MANAGER, "--port", &port.to_string()])
    }

    async fn cli(&self, verb: &[&str], args: &[&str]) -> Result<String> {
        let output = timeout(DEADLINE, self.command(verb).args(args).output())
            .await
            .with_context(|| format!("waiting for gateway {verb:?} {args:?}"))??;
        assert!(
            output.status.success(),
            "gateway {verb:?} {args:?}: {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?)
    }

    async fn status(&self) -> Result<Value> {
        Ok(serde_json::from_str(&self.cli(&["status"], &[]).await?)?)
    }

    async fn start(&self) -> Result<Child> {
        let mut child = self.run(0).stdout(Stdio::null()).spawn()?;
        let pid = child.id().context("missing supervisor child PID")?;
        let pid_text = pid.to_string();
        let args = ["--pid", pid_text.as_str()];
        tokio::select! {
            exit = child.wait() => bail!("owner exited before readiness: {}", exit?),
            ready = self.cli(&["service", "ready"], &args) => { ready?; }
        }
        let status = self.status().await?;
        assert_eq!(status["pid"], pid, "{status}");
        assert_eq!(status["supervisor"], MANAGER);
        assert_eq!(status["state"], "ready", "{status}");
        assert_eq!(status["accepting_work"], true);
        assert!(matches!(
            self.lock_file()?.try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));
        Ok(child)
    }

    fn lock_file(&self) -> Result<fs::File> {
        Ok(fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(self.home.path().join("gateway-owner.lock"))?)
    }

    fn assert_unlocked(&self) -> Result<()> {
        self.lock_file()?
            .try_lock()
            .context("owner did not release the profile")?;
        Ok(())
    }

    async fn exited(&self, mut owner: Child, clean: bool) -> Result<()> {
        let exit = timeout(DEADLINE, owner.wait())
            .await
            .context("waiting for owner exit")??;
        let code = exit.code().context("owner died from a signal")?;
        assert_eq!(code == 0, clean, "unexpected supervisor exit: {exit}");
        self.assert_unlocked()
    }

    async fn drain(&self, owner: Child) -> Result<()> {
        self.cli(&["drain"], &[]).await?;
        self.exited(owner, true).await
    }

    async fn restart(&self, session: &str) -> Result<String> {
        let output = self.cli(&["restart"], &["--session", session]).await?;
        let ack: Value = serde_json::from_str(&output)?;
        let id = ack["operation_id"]
            .as_str()
            .context("restart operation ID")?;
        assert!(!id.trim().is_empty());
        assert_eq!(
            ack,
            json!({"operation_id":id,"session_id":session,"state":"restarting"})
        );
        Ok(id.to_owned())
    }

    async fn chat(&self, args: &[&str]) -> Result<Vec<Value>> {
        self.cli(&["chat"], args)
            .await?
            .lines()
            .map(|line| serde_json::from_str(line).with_context(|| line.to_owned()))
            .collect()
    }

    async fn submit(&self, args: &[&str]) -> Result<String> {
        let records = self.chat(args).await?;
        let accepted = only_record(&records, "prompt.accepted");
        let session = accepted["session_id"]
            .as_str()
            .context("submitted session ID")?;
        let complete = only_record(&records, "message.complete");
        assert_eq!(complete["session_id"], session);
        assert_eq!(complete["payload"]["status"], "complete");
        assert_eq!(complete["payload"]["text"], answer(args.last().unwrap()));
        Ok(session.to_owned())
    }

    async fn resume(&self, session: &str) -> Result<Value> {
        let records = self.chat(&["--session", session, "--resume"]).await?;
        let snapshot = only_record(&records, "session.resume");
        assert_eq!(snapshot["session_id"], session);
        assert_eq!(snapshot["payload"]["running"], false);
        Ok(snapshot["payload"].clone())
    }

    async fn notice_once(&self, session: &str, operation: &str, state: &str) -> Result<Value> {
        let snapshot = self.resume(session).await?;
        let notice = &snapshot["restart"];
        assert_eq!(notice["operation_id"], operation, "{notice}");
        assert_eq!(notice["session_id"], session);
        assert_eq!(notice["state"], state);
        let again = self.resume(session).await?;
        assert!(again.get("restart").is_none(), "duplicate notice: {again}");
        assert_eq!(again["messages"], snapshot["messages"]);
        Ok(snapshot)
    }
}

fn only_record<'a>(records: &'a [Value], kind: &str) -> &'a Value {
    let mut matching = records.iter().filter(|record| record["type"] == kind);
    let record = matching
        .next()
        .unwrap_or_else(|| panic!("missing {kind}: {records:?}"));
    assert!(matching.next().is_none(), "duplicate {kind}: {records:?}");
    record
}

// The original five-table profile, before transcript search and managed skill history.
// Do not open a current library here or merely downgrade its version number.
fn version_one_profile(home: &Path) -> Result<()> {
    fs::create_dir_all(home.join("sessions").join(SAVED))?;
    let connection = Connection::open(home.join(db::FILE))?;
    connection.execute_batch(r#"
        CREATE TABLE conversations(id TEXT PRIMARY KEY NOT NULL, format INTEGER NOT NULL, summary TEXT, authority TEXT);
        CREATE TABLE turns(conversation TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
            position INTEGER NOT NULL, body TEXT NOT NULL, PRIMARY KEY(conversation,position));
        CREATE TABLE receipts(conversation TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
            position INTEGER NOT NULL, body TEXT NOT NULL, PRIMARY KEY(conversation,position));
        CREATE TABLE documents(name TEXT PRIMARY KEY NOT NULL, revision INTEGER NOT NULL, body TEXT NOT NULL);
        CREATE TABLE records(document TEXT NOT NULL REFERENCES documents(name) ON DELETE CASCADE,
            kind TEXT NOT NULL, id TEXT NOT NULL, position INTEGER NOT NULL, body TEXT NOT NULL, PRIMARY KEY(document,kind,id));
        PRAGMA user_version = 1;
        INSERT INTO documents VALUES ('catalog', 1, '{"version":1}');
    "#)?;
    let record = json!({"id":SAVED,"title":"Before upgrade","source":{"kind":"native"},
        "created_at":"2024-01-01T00:00:00Z","updated_at":"2024-01-01T00:00:00Z"});
    connection.execute(
        "INSERT INTO records VALUES ('catalog','session',?1,0,?2)",
        [SAVED, &record.to_string()],
    )?;
    let id = format!("sessions/{SAVED}");
    connection.execute("INSERT INTO conversations (id,format) VALUES (?1,1)", [&id])?;
    let turn = json!({"prompt":"Old prompt","model":"fixture-model","status":{"state":"complete"},
        "entries":[{"role":"assistant","text":"Old reply","calls":[]}]});
    connection.execute("INSERT INTO turns VALUES (?1,0,?2)", [id, turn.to_string()])?;
    drop(connection);
    assert!(db::open_current_read_only(home)?.is_none());
    Ok(())
}
