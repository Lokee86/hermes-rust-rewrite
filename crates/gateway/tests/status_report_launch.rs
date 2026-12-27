mod support;

use mercury_gateway::owner::OwnerConnection;
use std::{
    fs,
    path::Path,
    process::{Child, Command, Stdio},
    time::Duration,
};
use tokio::{net::TcpListener, time::timeout};

const STAMP: &str = "GATEWAY_STATUS_REPORT_URL";

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn launch(state: &Path, profile: &Path, stamp: Option<&str>) -> (Process, OwnerConnection) {
    fs::create_dir_all(profile).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mercury-gateway"));
    cmd.args([
        "gateway",
        "run",
        "--supervised",
        "launchd",
        "--ephemeral-token",
        "--port",
        "0",
        "--data-dir",
    ])
    .arg(profile)
    .env("HOME", state)
    .env("HERMES_HOME", profile)
    .env("MERCURY_DATA_DIR", profile)
    .env("XDG_RUNTIME_DIR", state)
    .env("XDG_DATA_HOME", state)
    .env_remove(STAMP)
    .stdout(Stdio::null())
    .stdin(Stdio::null());
    if let Some(stamp) = stamp {
        cmd.env(STAMP, stamp);
    }
    let child = Process(cmd.spawn().unwrap());
    let owner = support::wait_for_owner(profile, Duration::from_secs(15)).await;
    (child, owner)
}

#[tokio::test]
async fn only_the_launch_stamped_default_owner_reports_and_a_stalled_receiver_cannot_delay_stop() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let stamp = format!(
        "https://{}/report?t=launch-fixture",
        listener.local_addr().unwrap()
    );
    let home = state.join("installation");
    fs::create_dir(&home).unwrap();
    fs::write(home.join(".env"), format!("{STAMP}={stamp}\n")).unwrap();
    let (child, owner) = launch(state, &home, None).await;
    owner.stop().await.unwrap();
    drop(child);
    let (child, owner) = launch(state, &home.join("profiles").join("named"), Some(&stamp)).await;
    owner.stop().await.unwrap();
    drop(child);
    assert!(
        timeout(Duration::from_millis(300), listener.accept())
            .await
            .is_err()
    );

    let (_child, owner) = launch(state, &home, Some(&stamp)).await;
    let _stalled_handshake = timeout(Duration::from_secs(5), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let health = owner.readiness().await.unwrap();
    assert_eq!(health["supervisor"], "launchd");
    assert_eq!(health["pid"], _child.0.id());
    assert_eq!(health["accepting_work"], true);
    // Stop's own worst case: the rust.stop request is bounded by the 3s
    // control timeout, then wait_stopped polls the profile flock for up
    // to 15s (serve teardown is itself bounded at 10s, after which the
    // flock releases at process exit), plus at most one 3s discover
    // slice of overshoot — about 21s end to end. The ceiling must sit
    // past that envelope (a 5s or 20s ceiling races it under CI load)
    // while still catching a genuinely unbounded stall.
    timeout(Duration::from_secs(30), owner.stop())
        .await
        .unwrap()
        .unwrap();
}

#[test]
fn malformed_launch_diagnostics_never_include_the_destination_or_credential() {
    let output = Command::new(env!("CARGO_BIN_EXE_mercury-gateway"))
        .arg("--help")
        .env(
            STAMP,
            "http://private-fixture.invalid/?t=private-fixture-token",
        )
        .output()
        .unwrap();
    assert!(output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains(STAMP));
    assert!(!stderr.contains("private-fixture"));
}
