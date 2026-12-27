use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use std::{num::NonZeroU32, path::Path, time::Duration};
use tokio::time::{sleep, timeout};

const HELP: &str = "mercury gateway service systemd --data-dir ABSOLUTE
mercury gateway service launchd --data-dir ABSOLUTE
mercury gateway service ready --data-dir ABSOLUTE [--pid PID]";

pub(super) async fn run(mut args: impl Iterator<Item = String>) -> Result<()> {
    let command = args.next().context(HELP)?;
    if matches!(command.as_str(), "--help" | "-h") {
        println!("{HELP}");
        return Ok(());
    }
    let mut root = None;
    let mut pid = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--data-dir" if root.is_none() => {
                root = Some(
                    args.next()
                        .context("--data-dir requires an absolute path")?,
                );
            }
            "--pid" if command == "ready" && pid.is_none() => {
                pid = Some(
                    args.next()
                        .context("--pid requires a PID")?
                        .parse::<NonZeroU32>()
                        .context("Invalid gateway PID")?,
                );
            }
            _ => bail!("Unexpected gateway service option: {arg}. Use gateway service --help"),
        }
    }
    let home = root.context("Gateway service requires --data-dir ABSOLUTE")?;
    let root = service_path(Path::new(&home))?;
    match command.as_str() {
        "ready" => {
            let reply = wait_for_ready(Path::new(root), pid, Duration::from_secs(30)).await?;
            println!("{reply}");
        }
        "systemd" => print!(
            "{}",
            systemd(service_path(&std::env::current_exe()?)?, root)?
        ),
        "launchd" => print!(
            "{}",
            launchd(service_path(&std::env::current_exe()?)?, root)
        ),
        _ => bail!("Unknown gateway service command: {command}. Use gateway service --help"),
    }
    Ok(())
}

fn service_path(path: &Path) -> Result<&str> {
    ensure!(path.is_absolute(), "Gateway service paths must be absolute");
    let text = path
        .to_str()
        .context("Gateway service paths must be valid UTF-8")?;
    ensure!(
        !text.contains(char::is_control) && !text.contains(['\u{fffe}', '\u{ffff}']),
        "Invalid character in gateway service path"
    );
    Ok(text)
}

// format! substitutes the template fields once, even when a path contains {root} or {exe}.
fn systemd(exe: &str, root: &str) -> Result<String> {
    // systemd rejects quotes and backslashes in the executable even after unquoting.
    // Its path lookup also precedes dollar expansion in the argument vector.
    ensure!(
        !exe.contains(['\'', '"', '$']),
        "Unsupported systemd executable path"
    );
    #[cfg(unix)]
    ensure!(!exe.contains('\\'), "Unsupported systemd executable path");
    fn argument(value: &str) -> String {
        value
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('%', "%%")
            .replace('$', "$$")
    }
    Ok(format!(
        include_str!("../../../../../packaging/linux/mercury-gateway.service.in"),
        exe = argument(exe),
        root = argument(root),
        profile = blake3::hash(root.as_bytes()).to_hex(),
    ))
}

fn launchd(exe: &str, root: &str) -> String {
    fn xml(value: &str) -> String {
        value
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', "&apos;")
    }
    format!(
        include_str!(
            "../../../../../packaging/macos/io.github.itsflownium.mercury.gateway.plist.in"
        ),
        exe = xml(exe),
        root = xml(root),
        profile = blake3::hash(root.as_bytes()).to_hex(),
    )
}

fn ready(reply: &Value, expected: Option<NonZeroU32>) -> bool {
    let pid = reply["pid"]
        .as_u64()
        .and_then(|id| u32::try_from(id).ok())
        .and_then(NonZeroU32::new);
    reply["state"] == "ready"
        && reply["accepting_work"] == true
        && matches!(reply["supervisor"].as_str(), Some("systemd" | "launchd"))
        && pid.is_some_and(|id| expected.is_none_or(|wanted| id == wanted))
}

async fn probe(root: &Path, pid: Option<NonZeroU32>) -> Result<Value> {
    let owner = super::discover(root)
        .await?
        .context("No gateway owns this profile")?;
    let reply = owner.readiness().await?;
    ensure!(
        ready(&reply, pid),
        "The expected supervised gateway is not accepting work"
    );
    Ok(reply)
}

async fn wait_for_ready(root: &Path, pid: Option<NonZeroU32>, bound: Duration) -> Result<Value> {
    // Discovery can race profile creation or a retiring owner. Re-discover on every
    // attempt and include both private control exchanges in the same deadline.
    let mut last = anyhow::anyhow!("Gateway discovery did not complete");
    timeout(bound, async {
        loop {
            match probe(root, pid).await {
                Ok(reply) => return reply,
                Err(error) => last = error,
            }
            sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .map_err(|_| last.context("Timed out waiting for supervised gateway readiness"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn service_requires_one_explicit_local_profile_and_scopes_pid_to_ready() {
        let home = std::env::temp_dir();
        let root = home.to_str().unwrap();
        for args in [
            vec!["systemd"],
            vec!["launchd", "--data-dir"],
            vec!["ready", "--data-dir", "relative"],
            vec!["other", "--data-dir", root],
            vec!["launchd", "--pid", "7", "--data-dir", root],
            vec!["systemd", "--data-dir", root, "--data-dir", root],
            vec![
                "ready",
                "--data-dir",
                root,
                "--url",
                "https://example.invalid",
            ],
            vec!["ready", "--data-dir", root, "--pid", "7", "--pid", "8"],
            vec!["ready", "--data-dir", root, "--pid"],
            vec!["ready", "--data-dir", root, "--pid", "0"],
            vec!["ready", "--data-dir", root, "--pid", "-1"],
            vec!["ready", "--data-dir", root, "--pid", "4294967296"],
        ] {
            assert!(
                run(args.iter().map(|arg| arg.to_string())).await.is_err(),
                "{args:?}"
            );
        }
        for suffix in ["\nExecStart=bad", "\r", "\0", "\t", "\u{ffff}", "\u{fffe}"] {
            assert!(service_path(&home.join(suffix)).is_err());
        }
        assert_eq!(service_path(&home).unwrap(), root);
        for action in ["systemd", "launchd"] {
            run([action, "--data-dir", root].into_iter().map(String::from))
                .await
                .unwrap();
        }
    }

    #[test]
    fn readiness_requires_a_supervised_accepting_owner_and_matching_pid() {
        let mut reply =
            json!({"state":"ready", "accepting_work":true, "supervisor":"systemd", "pid":42});
        assert!(ready(&reply, None));
        assert!(ready(&reply, NonZeroU32::new(42)));
        assert!(!ready(&reply, NonZeroU32::new(43)));
        reply["supervisor"] = json!("launchd");
        assert!(ready(&reply, None));
        for (key, value) in [
            ("state", json!("draining")),
            ("accepting_work", json!(false)),
            ("accepting_work", json!("true")),
            ("supervisor", json!("manual")),
            ("supervisor", Value::Null),
            ("pid", Value::Null),
            ("pid", json!("42")),
            ("pid", json!(0)),
            ("pid", json!(-1)),
            ("pid", json!(4294967296u64)),
        ] {
            let mut other = reply.clone();
            other[key] = value;
            assert!(!ready(&other, None), "{other}");
        }
    }

    #[tokio::test]
    async fn readiness_times_out_without_creating_a_profile() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("absent");
        let error = wait_for_ready(&home, None, Duration::from_millis(20))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("Timed out"));
        assert!(!home.exists());
    }

    #[test]
    fn systemd_starts_the_owner_and_checks_its_pid_with_literal_paths() {
        let exe = "/opt/Mercury %i/mercury";
        let root = r#"/srv/a b/"quoted"\%n/${HOME}/$MAINPID;{exe}"#;
        let unit = systemd(exe, root).unwrap();
        let command = r#""/opt/Mercury %%i/mercury" gateway"#;
        let profile = r#"--data-dir "/srv/a b/\"quoted\"\\%%n/$${HOME}/$$MAINPID;{exe}""#;
        let commands: Vec<_> = unit
            .lines()
            .filter(|line| line.starts_with("Exec"))
            .collect();
        assert_eq!(
            commands,
            [
                format!("ExecStart={command} run --supervised systemd --port 0 {profile}"),
                format!("ExecStartPost={command} service ready {profile} --pid $MAINPID"),
            ]
        );
        for setting in [
            "Type=exec",
            "Restart=on-failure",
            "KillSignal=SIGTERM",
            "TimeoutStopSec=90s",
            "WantedBy=default.target",
        ] {
            assert!(unit.lines().any(|line| line == setting), "{setting}");
        }
        for invalid in ["/a'file", "/a\"file", "/a$file"] {
            assert!(systemd(invalid, root).is_err(), "{invalid}");
        }
        #[cfg(unix)]
        assert!(systemd(r"/a\file", root).is_err());
    }

    #[test]
    fn launchd_keeps_arguments_separate_and_restarts_only_after_failure() {
        let exe = "/Applications/A & B/{root}/mercury";
        let root = "/srv/a b/'\"<&>/{exe}";
        let plist = launchd(exe, root);
        let args: Vec<_> = plist
            .split_once("<array>")
            .unwrap()
            .1
            .split_once("</array>")
            .unwrap()
            .0
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect();
        assert_eq!(
            args,
            [
                "<string>/Applications/A &amp; B/{root}/mercury</string>",
                "<string>gateway</string>",
                "<string>run</string>",
                "<string>--supervised</string>",
                "<string>launchd</string>",
                "<string>--port</string>",
                "<string>0</string>",
                "<string>--data-dir</string>",
                "<string>/srv/a b/&apos;&quot;&lt;&amp;&gt;/{exe}</string>",
            ]
        );
        assert!(plist.contains("<key>RunAtLoad</key><true/>"));
        assert!(plist.contains("<key>KeepAlive</key><dict>"));
        assert!(plist.contains("<key>SuccessfulExit</key><false/>"));
        assert!(plist.contains("<key>ExitTimeOut</key><integer>90</integer>"));
        fn label(plist: &str) -> &str {
            plist
                .split_once("<key>Label</key><string>")
                .unwrap()
                .1
                .split_once("</string>")
                .unwrap()
                .0
        }
        assert_eq!(label(&plist), label(&launchd("/bin/mercury", root)));
        assert_ne!(
            label(&plist),
            label(&launchd(exe, "/other/a b/'\"<&>/{exe}"))
        );
    }
}
