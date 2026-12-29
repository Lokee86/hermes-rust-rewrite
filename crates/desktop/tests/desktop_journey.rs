//! Opt-in measurement using a real Desktop process, a new profile and a local provider.
#![cfg(feature = "ui-test")]

use axum::{Json, Router, body::Body, http::header, routing::post};
use iced::futures::{FutureExt, StreamExt, stream};
use mercury_gateway::owner::discover;
use serde_json::{Value, json};
use std::{
    convert::Infallible,
    env, fs,
    path::Path,
    process::{Child, Command},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::time::{sleep, timeout};

struct Desktop(Child);

impl Drop for Desktop {
    fn drop(&mut self) {
        if self.0.try_wait().is_ok_and(|exit| exit.is_none()) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

#[cfg(unix)]
fn resident_bytes(child: &Child) -> u64 {
    let output = Command::new("ps")
        .args(["-o", "rss=", "-p", &child.id().to_string()])
        .output()
        .unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout)
        .unwrap()
        .trim()
        .parse::<u64>()
        .unwrap()
        * 1024
}

#[cfg(windows)]
fn resident_bytes(child: &Child) -> u64 {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    let mut counters = PROCESS_MEMORY_COUNTERS::default();
    let size = std::mem::size_of_val(&counters) as u32;
    // SAFETY: the borrowed child handle stays live and counters has the stated size.
    let ok = unsafe { K32GetProcessMemoryInfo(child.as_raw_handle(), &mut counters, size) };
    assert_ne!(ok, 0, "{}", std::io::Error::last_os_error());
    counters.WorkingSetSize as u64
}

fn launch(exe: &Path, home: &Path, profile: &Path, port: u16) -> Desktop {
    let mut command = Command::new(exe);
    // Keep only OS runtime and display settings. No saved endpoint, proxy or provider credentials.
    command.env_clear();
    for name in [
        "PATH",
        "LANG",
        "LC_ALL",
        "TMPDIR",
        "TEMP",
        "TMP",
        "SystemRoot",
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "XDG_RUNTIME_DIR",
        "XAUTHORITY",
        "WGPU_BACKEND",
        "ICED_BACKEND",
    ] {
        if let Some(value) = env::var_os(name) {
            command.env(name, value);
        }
    }
    let child = command
        .current_dir(home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("APPDATA", home)
        .env("LOCALAPPDATA", home)
        .env("MERCURY_DATA_DIR", profile)
        .env("MERCURY_TEST_JOURNEY_PORT", port.to_string())
        .env("MERCURY_BASE_URL", format!("http://127.0.0.1:{port}/v1"))
        .env("MERCURY_API_KEY", "")
        .env("MERCURY_MODEL", "journey-fixture")
        .spawn()
        .unwrap();
    Desktop(child)
}

async fn measure(exe: &Path, port: u16, home: &Path, profile: &Path) -> Value {
    fs::write(
        profile.join("agent-settings.json"),
        br#"{"plugin_auto_update":false}"#,
    )
    .unwrap();
    let start = Instant::now();
    let mut app = launch(exe, home, profile, port);
    while !profile.join("journey.ready").exists() {
        assert!(
            app.0.try_wait().unwrap().is_none(),
            "Desktop quit before becoming ready"
        );
        sleep(Duration::from_millis(10)).await;
    }
    let startup = start.elapsed();
    sleep(Duration::from_secs(2)).await;
    let rss = resident_bytes(&app.0);
    assert!(rss > 0);
    while app.0.try_wait().unwrap().is_none() {
        sleep(Duration::from_millis(25)).await;
    }
    assert!(app.0.wait().unwrap().success());
    let mut metrics: Value =
        serde_json::from_slice(&fs::read(profile.join("journey.json")).unwrap()).unwrap();
    metrics["startup_us"] = json!(startup.as_micros());
    metrics["idle_rss_bytes"] = json!(rss);
    record_platform(&mut metrics);
    metrics
}

fn record_platform(metrics: &mut Value) {
    // Older packaged probes omitted both fields. Keep same-target runs usable
    // and identify the fallback instead of silently claiming a measured target.
    if metrics.get("os").is_none() && metrics.get("arch").is_none() {
        metrics["os"] = json!(env::consts::OS);
        metrics["arch"] = json!(env::consts::ARCH);
        metrics["platform_source"] = json!("runner");
    }
}

#[tokio::test]
#[ignore = "needs a graphical session and a Desktop build with ui-test"]
async fn isolated_desktop_journey() {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let count = Arc::new(AtomicUsize::new(0));
    let observed = count.clone();
    let route = post(move |Json(body): Json<Value>| async move {
        observed.fetch_add(1, Ordering::SeqCst);
        assert_eq!(body["model"], "journey-fixture");
        let delta = json!({"choices":[{"index":0,"delta":{"content":"journey-stream-marker"},"finish_reason":null}]});
        // Keep the stream open until Desktop actually interrupts it.
        let first = stream::once(async move { Ok::<_, Infallible>(format!("data: {delta}\n\n")) });
        (
            [(header::CONTENT_TYPE, "text/event-stream")],
            Body::from_stream(first.chain(stream::pending())),
        )
    });
    let server = tokio::spawn(async move {
        axum::serve(listener, Router::new().route("/v1/chat/completions", route))
            .await
            .unwrap();
    });
    let exe = env::var_os("MERCURY_TEST_DESKTOP_EXE")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_mercury").into());
    let binary = Path::new(&exe).canonicalize().unwrap();
    let home = tempfile::tempdir().unwrap();
    let profile = home.path().canonicalize().unwrap().join("profile");
    fs::create_dir(&profile).unwrap();
    assert!(discover(&profile).await.unwrap().is_none());
    let sample = std::panic::AssertUnwindSafe(measure(&binary, port, home.path(), &profile));
    let outcome = timeout(Duration::from_secs(90), sample.catch_unwind()).await;
    // Desktop can launch a separate persistent gateway. Stop only the owner
    // of our fresh profile, including when the window timed out or panicked.
    if let Some(owner) = discover(&profile).await.unwrap() {
        owner.stop().await.unwrap();
        assert!(discover(&profile).await.unwrap().is_none());
    }
    server.abort();
    let mut result = outcome
        .expect("Desktop did not finish the journey. Check the display and ui-test feature.")
        .unwrap_or_else(|error| std::panic::resume_unwind(error));
    assert_eq!(count.load(Ordering::SeqCst), 1);
    for name in ["startup_us", "idle_rss_bytes", "first_delta_us", "stop_us"] {
        assert!(result[name].as_u64().is_some_and(|n| n > 0), "{result}");
    }
    result["executable_sha256"] = json!(fingerprint(&binary));
    println!("Desktop journey {result}");
    if let Some(path) = env::var_os("MERCURY_JOURNEY_LIMITS") {
        let data = fs::read(path).expect("Could not read journey limits");
        let limits: Limits = serde_json::from_slice(&data).expect("Invalid journey limits");
        if let Err(reason) = limits.check(&result) {
            panic!("{reason}");
        }
    }
}

fn fingerprint(path: &Path) -> String {
    use ring::digest::{Context, SHA256};
    use std::io::Read;
    // Read after measurement, so the hash operation cannot warm the launch.
    let mut file = fs::File::open(path).unwrap();
    let mut context = Context::new(&SHA256);
    let mut buffer = [0; 65536];
    loop {
        let len = file.read(&mut buffer).unwrap();
        if len == 0 {
            break;
        }
        context.update(&buffer[..len]);
    }
    context
        .finish()
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Limits {
    os: String,
    arch: String,
    debug_assertions: Option<bool>,
    startup_us: u64,
    idle_rss_bytes: u64,
    first_delta_us: u64,
    stop_us: u64,
}

impl Limits {
    fn check(&self, result: &Value) -> Result<(), String> {
        if result["os"].as_str() != Some(&self.os) || result["arch"].as_str() != Some(&self.arch) {
            return Err(format!(
                "Expected limits for {} {}",
                result["os"], result["arch"]
            ));
        }
        if let Some(expected) = self.debug_assertions
            && result["debug_assertions"].as_bool() != Some(expected)
        {
            return Err(format!(
                "Expected debug_assertions={expected} in the measured executable"
            ));
        }
        for (name, limit) in [
            ("startup_us", self.startup_us),
            ("idle_rss_bytes", self.idle_rss_bytes),
            ("first_delta_us", self.first_delta_us),
            ("stop_us", self.stop_us),
        ] {
            let value = result[name]
                .as_u64()
                .filter(|n| *n > 0)
                .ok_or_else(|| format!("Missing or invalid {name}"))?;
            if value > limit {
                return Err(format!("{name} measured {value}, limit {limit}"));
            }
        }
        Ok(())
    }
}

#[test]
fn limits_require_the_same_platform_and_check_every_metric() {
    let baseline = json!({
        "os":"test", "arch":"cpu", "startup_us":2, "idle_rss_bytes":3,
        "first_delta_us":4, "stop_us":5
    });
    let limits: Limits = serde_json::from_value(baseline.clone()).unwrap();
    limits.check(&baseline).unwrap();
    for name in ["startup_us", "idle_rss_bytes", "first_delta_us", "stop_us"] {
        let mut sample = baseline.clone();
        sample[name] = json!(sample[name].as_u64().unwrap() + 1);
        assert!(limits.check(&sample).unwrap_err().contains(name));
        sample[name] = Value::Null;
        assert!(limits.check(&sample).is_err());
    }
    for name in ["os", "arch"] {
        let mut sample = baseline.clone();
        sample[name] = json!("different");
        assert!(limits.check(&sample).is_err());
    }
    let mut unknown = baseline;
    unknown["unrecognized"] = json!(2);
    assert!(serde_json::from_value::<Limits>(unknown).is_err());
}

#[test]
fn platform_comes_from_the_executable_when_available() {
    let mut sample = json!({"os":"windows", "arch":"aarch64"});
    record_platform(&mut sample);
    assert_eq!(sample, json!({"os":"windows", "arch":"aarch64"}));

    let mut legacy = json!({});
    record_platform(&mut legacy);
    assert_eq!(legacy["os"], env::consts::OS);
    assert_eq!(legacy["arch"], env::consts::ARCH);
    assert_eq!(legacy["platform_source"], "runner");

    let mut partial = json!({"os":"windows"});
    record_platform(&mut partial);
    assert!(partial.get("arch").is_none());
}

#[test]
fn windows_reference_checks_the_measured_executable_mode() {
    let limits: Limits =
        serde_json::from_str(include_str!("desktop_journey/windows-x86_64.json")).unwrap();
    let mut sample = json!({
        "os":"windows", "arch":"x86_64", "debug_assertions":false,
        "startup_us":1, "idle_rss_bytes":1, "first_delta_us":1, "stop_us":1
    });
    limits.check(&sample).unwrap();
    for value in [json!(true), json!("false"), Value::Null] {
        sample["debug_assertions"] = value;
        assert!(
            limits
                .check(&sample)
                .unwrap_err()
                .contains("debug_assertions")
        );
    }
}

#[path = "../build/revision.rs"]
mod revision;

#[test]
fn revision_tracks_real_inputs_for_attached_packed_and_detached_worktrees() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("checkout");
    let git = dir.path().join("shared");
    fs::create_dir(&root).unwrap();
    fs::write(root.join(".git"), "gitdir: ../shared/worktrees/test").unwrap();
    let branch = "refs/heads/topic";
    let head = git.join("worktrees/test/HEAD");
    let log = git.join("worktrees/test/logs/HEAD");
    let packed = git.join("packed-refs");
    let active = git.join(branch);
    for path in [&head, &log, &active, &packed] {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "fixture").unwrap();
    }
    let inputs = |attached: bool| {
        revision::inputs(&root, |args| match args {
            ["symbolic-ref", "--quiet", "HEAD"] => attached.then(|| branch.to_owned()),
            ["rev-parse", "--git-path", name] => {
                let path = match *name {
                    "HEAD" | "logs/HEAD" => git.join("worktrees/test").join(name),
                    _ => git.join(name),
                };
                Some(path.to_str().unwrap().to_owned())
            }
            _ => panic!("Unexpected Git query {args:?}"),
        })
    };
    assert_eq!(inputs(true), [head.clone(), active.clone()]);
    fs::remove_file(active).unwrap();
    assert_eq!(inputs(true), [head.clone(), packed, log]);
    assert_eq!(inputs(false), [head]);
    assert!(revision::inputs(&root, |_| None).is_empty());
}

#[test]
fn revision_resolves_relative_paths_at_the_checkout_root() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join(".git")).unwrap();
    let head = root.join(".git/HEAD");
    fs::write(&head, "detached").unwrap();
    let inputs = revision::inputs(root, |args| {
        (args == ["rev-parse", "--git-path", "HEAD"]).then(|| ".git/HEAD".to_owned())
    });
    assert_eq!(inputs, [head]);
}

#[test]
fn revision_follows_the_checkout_even_with_a_shared_cargo_target() {
    // Exercise Cargo's build-script cache without compiling Mercury or changing a real Git checkout.
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("target");
    for (name, digit) in [("first", "1"), ("second", "2")] {
        let root = dir.path().join(name);
        let pkg = root.join("crates/desktop");
        for child in [
            ".cargo",
            ".git/refs",
            ".git/objects",
            "crates/desktop/build",
            "crates/desktop/src",
        ] {
            fs::create_dir_all(root.join(child)).unwrap();
        }
        fs::write(root.join(".git/HEAD"), format!("{}\n", digit.repeat(40))).unwrap();
        fs::write(
            root.join(".cargo/config.toml"),
            include_str!("../../../.cargo/config.toml"),
        )
        .unwrap();
        fs::write(
            pkg.join("Cargo.toml"),
            "[package]\nname='revision-check'\nversion='0.0.0'\nedition='2024'\n",
        )
        .unwrap();
        fs::write(pkg.join("build.rs"), include_str!("../build.rs")).unwrap();
        fs::write(
            pkg.join("build/revision.rs"),
            include_str!("../build/revision.rs"),
        )
        .unwrap();
        fs::write(
            pkg.join("src/main.rs"),
            r#"fn main(){print!("{}", env!("MERCURY_DESKTOP_SOURCE_REVISION"));}"#,
        )
        .unwrap();
    }
    let (current, legacy) = revision::SOURCE_REVISION_KEYS;
    let run = |name: &str, overrides: &[(&str, &str)]| {
        let output = Command::new(env!("CARGO"))
            .args(["run", "--quiet", "--offline"])
            .current_dir(dir.path().join(name).join("crates/desktop"))
            .env("CARGO_TARGET_DIR", &target)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove(current)
            .env_remove(legacy)
            .envs(overrides.iter().copied())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    assert_eq!(run("first", &[]), "1".repeat(40));
    assert_eq!(run("second", &[]), "2".repeat(40));
    assert_eq!(run("first", &[]), "1".repeat(40));

    // Explicit overrides win, then removing them restores automatic discovery.
    assert_eq!(run("first", &[(legacy, "abc1234")]), "abc1234");
    let both = [
        ("MERCURY_DESKTOP_SOURCE_REVISION", "def4567"),
        (legacy, "abc1234"),
    ];
    assert_eq!(run("first", &both), "def4567");
    assert_eq!(run("first", &[]), "1".repeat(40));
}
