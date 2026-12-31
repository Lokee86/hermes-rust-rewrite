mod support;

use mercury_gateway::{
    client::{ClientOptions, GatewayClient},
    owner,
};
use serde_json::{Value, json};
use std::{
    path::Path,
    process::{Child, Command, Output, Stdio},
    time::Duration,
};
use tokio::time::{Instant, sleep};

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn gateway_command(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_mercury-gateway"));
    command
        .args(["gateway", "run", "--ephemeral-token", "--port", "0", "--data-dir"])
        .arg(root)
        .env("MERCURY_DATA_DIR", root)
        .env("MERCURY_BASE_URL", "http://127.0.0.1:1/v1")
        .env("MERCURY_MODEL", "owner-test")
        .env_remove("MERCURY_API_KEY")
        .env_remove("MERCURY_PROVIDER_KIND")
        .env_remove("MERCURY_DASHBOARD_PUBLIC_URL")
        .env_remove("MERCURY_DASHBOARD_SESSION_TOKEN")
        .env_remove("MERCURY_DASHBOARD_BASIC_AUTH_USERNAME")
        .env_remove("MERCURY_DASHBOARD_BASIC_AUTH_PASSWORD")
        .env_remove("MERCURY_DASHBOARD_BASIC_AUTH_PASSWORD_HASH")
        .stdin(Stdio::null())
        .stdout(Stdio::null());
    command
}
fn launch(root: &Path) -> Process {
    Process(gateway_command(root).spawn().unwrap())
}
async fn ready(home: &Path) -> owner::OwnerConnection {
    support::wait_for_owner(home, Duration::from_secs(10)).await
}

fn profile_cli(home: &Path, one_shot: bool) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_mercury-gateway"));
    if one_shot {
        command.args(["client", "--method", "profiles.describe"]);
    } else {
        command.args(["admin", "profiles", "describe"]);
    }
    for key in ["MERCURY_GATEWAY_URL", "MERCURY_DASHBOARD_SESSION_TOKEN", "MERCURY_GATEWAY_TOKEN"] {
        command.env_remove(key).env_remove(mercury_engine::environment::legacy(key).unwrap());
    }
    command
        .env("MERCURY_DATA_DIR", home)
        .env("NO_PROXY", "127.0.0.1")
        .env("no_proxy", "127.0.0.1")
        .stdin(Stdio::null())
        .kill_on_drop(true);
    command
}

async fn cli_output(command: &mut tokio::process::Command) -> Output {
    tokio::time::timeout(Duration::from_secs(10), command.output())
        .await.expect("profile CLI did not exit").unwrap()
}

#[tokio::test]
async fn invalid_provider_never_creates_the_gateway_home() {
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().join("uninitialized");
    let output = cli_output(tokio::process::Command::new(env!("CARGO_BIN_EXE_mercury-gateway"))
        .args(["gateway", "run", "--ephemeral-token", "--port", "0"])
        .env("MERCURY_DATA_DIR", &root)
        .env("MERCURY_PROVIDER_KIND", "auto")
        .env("MERCURY_COMMANDCODE_ZDR", "on")
        .env(mercury_engine::environment::legacy("MERCURY_BASE_URL").unwrap(), "http://127.0.0.1:1")
        .env("MERCURY_BASE_URL", "file:///invalid")
        .kill_on_drop(true)).await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success() && stderr.contains("Invalid MERCURY_BASE_URL"), "{stderr}");
    assert!(!root.try_exists().unwrap());
}

async fn assert_cli_profile(command: &mut tokio::process::Command, expected: &str) {
    let output = cli_output(command).await;
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(reply["name"], expected, "{reply}");
}

async fn cli_refusal(command: &mut tokio::process::Command, stage: &str) -> Value {
    let output = cli_output(command).await;
    assert!(!output.status.success(), "{}", String::from_utf8_lossy(&output.stdout));
    assert!(output.stdout.is_empty(), "{}", String::from_utf8_lossy(&output.stdout));
    let reply: Value = serde_json::from_slice(&output.stderr)
        .unwrap_or_else(|error| panic!("{error}: {}", String::from_utf8_lossy(&output.stderr)));
    assert_eq!(reply["error"]["stage"], stage, "{reply}");
    reply
}

#[tokio::test]
async fn operator_profile_selection_uses_the_owning_registry() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let work = root.join("profiles/work");
    let sibling = root.join("profiles/sibling");
    let _owners = [launch(root), launch(&work), launch(&sibling)];
    for home in [root, work.as_path(), sibling.as_path()] {
        ready(home).await;
    }

    let cli = || profile_cli(&work, false);
    assert_cli_profile(&mut cli(), "work").await;
    for blank in ["", " \t "] {
        let refusal = cli_refusal(cli().env("MERCURY_GATEWAY_URL", blank), "arguments").await;
        assert_eq!(refusal["error"]["message"], "MERCURY_GATEWAY_URL must not be empty");
    }
    assert_cli_profile(cli().args(["--profile", "work"]), "work").await;
    let configured = || {
        let mut command = cli();
        command.env("MERCURY_GATEWAY_URL", "not a gateway URL");
        command
    };
    assert_cli_profile(configured().args(["--profile", "default"]), "default").await;
    assert_cli_profile(configured().args(["--profile", "sibling"]), "sibling").await;
    assert_cli_profile(configured().arg("--data-dir").arg(&sibling), "sibling").await;
    cli_refusal(configured().env("MERCURY_GATEWAY_TOKEN", "fixture"), "connect").await;
    cli_refusal(
        cli().args(["--url", " \t "]).env("MERCURY_GATEWAY_TOKEN", "fixture"),
        "connect",
    ).await;

    cli_refusal(cli().args(["--profile", "missing"]), "profile").await;
    assert!(!root.join("profiles/missing").exists());
    assert!(!work.join("profiles").exists());
    cli_refusal(
        cli().args(["--profile", "sibling", "--url", "http://127.0.0.1:1"]),
        "arguments",
    ).await;
    cli_refusal(configured().args(["--profile", "sibling", "--tls-ca", "unused.pem"]), "arguments").await;
}

#[tokio::test]
async fn operator_configured_gateway_shares_token_order_and_requires_tls_trust() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    let ca = home.join("cert.pem");
    let key = home.join("key.pem");
    std::fs::write(&ca, cert.pem()).unwrap();
    std::fs::write(&key, signing_key.serialize_pem()).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let _gateway = Process(gateway_command(home)
        .arg("--tls-cert").arg(&ca)
        .arg("--tls-key").arg(&key)
        .spawn().unwrap());
    let owner = ready(home).await;
    let url = owner.api_base_url();
    let token = owner.local_token().await.unwrap();
    let token_file = home.join("operator.token");
    std::fs::write(&token_file, format!("  {token}\n")).unwrap();

    // There is no local owner here; these invocations must use a gateway URL.
    let cli = |one_shot| profile_cli(&home.join("unserved"), one_shot);
    for one_shot in [false, true] {
        let configured = || {
            let mut command = cli(one_shot);
            command.env("MERCURY_GATEWAY_URL", &url).arg("--tls-ca").arg(&ca);
            command
        };
        assert_cli_profile(configured().env("MERCURY_GATEWAY_TOKEN", &token), "default").await;
        let legacy = |key| mercury_engine::environment::legacy(key).unwrap();
        assert_cli_profile(cli(one_shot)
            .env(legacy("MERCURY_GATEWAY_URL"), &url)
            .env(legacy("MERCURY_GATEWAY_TOKEN"), &token)
            .arg("--tls-ca").arg(&ca), "default").await;
        assert_cli_profile(configured()
            .env(legacy("MERCURY_GATEWAY_URL"), "invalid")
            .env(legacy("MERCURY_GATEWAY_TOKEN"), "wrong")
            .env("MERCURY_GATEWAY_TOKEN", &token), "default").await;
        assert_cli_profile(configured()
            .env("MERCURY_DASHBOARD_SESSION_TOKEN", &token)
            .env("MERCURY_GATEWAY_TOKEN", "wrong"), "default").await;
        assert_cli_profile(cli(one_shot)
            .env("MERCURY_GATEWAY_URL", "not a gateway URL")
            .env("MERCURY_DASHBOARD_SESSION_TOKEN", "wrong")
            .env("MERCURY_GATEWAY_TOKEN", "wrong")
            .args(["--url", &url]).arg("--tls-ca").arg(&ca)
            .arg("--token-file").arg(&token_file), "default").await;
    }

    let refused = cli_refusal(cli(false)
        .env("MERCURY_GATEWAY_URL", &url)
        .env("MERCURY_DASHBOARD_SESSION_TOKEN", "wrong")
        .env("MERCURY_GATEWAY_TOKEN", &token)
        .arg("--tls-ca").arg(&ca), "connect").await;
    assert_eq!(refused["error"]["reason"], "unauthorized");
    let untrusted = cli_refusal(cli(false)
        .env("MERCURY_GATEWAY_URL", &url)
        .env("MERCURY_GATEWAY_TOKEN", &token), "connect").await;
    assert_ne!(untrusted["error"]["reason"], "unauthorized", "{untrusted}");
}

#[tokio::test]
async fn managed_skill_cli_uses_the_private_owner_and_exact_review() {
    use mercury_engine::managed_skills::{FileEdit, Operation, SkillAction, Store};

    let dir = tempfile::tempdir().unwrap();
    let gateway = launch(dir.path());
    let owner = ready(dir.path()).await;
    let store = Store::new(dir.path());
    let review = store.propose(vec![Operation {
        name: "fixture".into(),
        action: SkillAction::Create,
        expected_revision: None,
        files: vec![FileEdit::Put {
            path: "SKILL.md".into(),
            content: "---\nname: fixture\ndescription: Review fixture\n---\nRead this fixture.\n".into(),
        }],
    }]).unwrap();
    let invoke = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_mercury-gateway"))
            .args(["gateway", "skills"])
            .args(args)
            .arg("--data-dir")
            .arg(dir.path())
            .output()
            .unwrap()
    };
    let show = invoke(&["show", &review.id]);
    assert!(show.status.success(), "{}", String::from_utf8_lossy(&show.stderr));
    let detail: serde_json::Value = serde_json::from_slice(&show.stdout).unwrap();
    assert_eq!(detail["revision"], review.revision);
    assert!(detail["changes"][0]["changed_files"][0]["after"]
        .as_str().unwrap().contains("Read this fixture."));

    assert!(!invoke(&["approve", &review.id, "stale"]).status.success());
    assert!(store.list(false).unwrap().is_empty());
    let revision = detail["revision"].as_str().unwrap();
    let approve = invoke(&["approve", &review.id, revision]);
    assert!(approve.status.success(), "{}", String::from_utf8_lossy(&approve.stderr));
    assert_eq!(store.list(false).unwrap()[0].name, "fixture");

    let protect = invoke(&["protect", "fixture", "1"]);
    assert!(protect.status.success(), "{}", String::from_utf8_lossy(&protect.stderr));
    assert!(!invoke(&["unprotect", "fixture", "1"]).status.success());
    assert!(store.list(false).unwrap()[0].protected);
    let unprotect = invoke(&["unprotect", "fixture", "2"]);
    assert!(unprotect.status.success(), "{}", String::from_utf8_lossy(&unprotect.stderr));
    assert!(!store.list(false).unwrap()[0].protected);

    owner.stop().await.unwrap();
    drop(gateway);
}

#[tokio::test]
async fn bundled_gateway_registers_discord_for_the_profile_owner() {
    let dir = tempfile::tempdir().unwrap();
    let _gateway = launch(dir.path());
    let owner = ready(dir.path()).await;
    let client = GatewayClient::new(ClientOptions::default());
    owner.connect(&client).await.unwrap();

    let discovery = client.request("rpc.discover", json!({})).await.unwrap();
    let methods = discovery["methods"].as_array().unwrap();
    for method in ["list", "create", "update"] {
        assert!(methods.contains(&json!(format!("messaging.profile.discord.{method}"))));
        assert_eq!(
            methods.contains(&json!(format!("messaging.profile.irc.{method}"))),
            cfg!(feature = "irc")
        );
        assert_eq!(
            methods.contains(&json!(format!("messaging.profile.signal.{method}"))),
            cfg!(feature = "signal")
        );
        assert_eq!(
            methods.contains(&json!(format!("messaging.profile.feishu.{method}"))),
            cfg!(feature = "feishu")
        );
        assert_eq!(
            methods.contains(&json!(format!("messaging.profile.qqbot.{method}"))),
            cfg!(feature = "qqbot")
        );
        assert_eq!(
            methods.contains(&json!(format!("messaging.profile.simplex.{method}"))),
            cfg!(feature = "simplex")
        );
        assert_eq!(
            methods.contains(&json!(format!("messaging.profile.mattermost.{method}"))),
            cfg!(feature = "mattermost")
        );
        assert_eq!(
            methods.contains(&json!(format!("messaging.profile.email.{method}"))),
            cfg!(feature = "email")
        );
        assert_eq!(
            methods.contains(&json!(format!("messaging.profile.ntfy.{method}"))),
            cfg!(feature = "ntfy")
        );
        assert_eq!(
            methods.contains(&json!(format!("messaging.profile.raft.{method}"))),
            cfg!(feature = "raft")
        );
    }
    let connection = client
        .request("messaging.profile.discord.create", json!({"name":"discord","settings":{}}))
        .await
        .unwrap();
    assert_eq!(connection["platform"], "discord");
    assert_eq!(connection["enabled"], false);
    let listed = client.request("messaging.profile.discord.list", json!({})).await.unwrap();
    assert_eq!(listed["connections"][0], connection);

    client.close();
    owner.stop().await.unwrap();
}

#[tokio::test]
async fn native_command_manifest_resolution_completion_and_execution_are_consistent() {
    let dir = tempfile::tempdir().unwrap();
    // Checkpoints are disabled by default. Make the setting explicit so this fixture
    // proves catalog visibility follows the profile setting.
    std::fs::write(
        dir.path().join("agent-settings.json"),
        r#"{"checkpoints_enabled":false}"#,
    )
    .unwrap();
    let _gateway = launch(dir.path());
    let owner = ready(dir.path()).await;
    let native = GatewayClient::new(ClientOptions::default());
    owner.connect(&native).await.unwrap();

    let catalog = native.request("commands.catalog", json!({})).await.unwrap();
    let commands = catalog["commands"].as_object().unwrap();
    assert_eq!(catalog["canon"]["/q"], "/queue");
    assert!(commands.contains_key("/cron"));
    assert!(commands.contains_key("/context"));
    assert!(!commands.contains_key("/rollback"));
    assert!(!commands.contains_key("/hb"));
    assert!(!commands.contains_key("/heartbeat"));
    assert!(!catalog["canon"].as_object().unwrap().contains_key("/hb"));
    assert!(
        !catalog["canon"]
            .as_object()
            .unwrap()
            .contains_key("/heartbeat")
    );
    let session = native
        .request("session.create", json!({"source":"tui"}))
        .await
        .unwrap();
    let sid = session["session_id"].as_str().unwrap();

    let resolved = native
        .request("command.resolve", json!({"name":"/CTX"}))
        .await
        .unwrap();
    assert_eq!(resolved["canonical"], "/context");
    assert_eq!(resolved["name"], "/ctx");
    assert_eq!(resolved["description"], commands["/context"]["description"]);
    assert_eq!(resolved["category"], "Info");

    let help = native
        .request("slash.exec", json!({"session_id":sid,"command":"/help"}))
        .await
        .unwrap();
    let mut help_result = help["result"].clone();
    let mut expected_catalog = catalog.clone();
    help_result.as_object_mut().unwrap().remove("archive");
    expected_catalog.as_object_mut().unwrap().remove("archive");
    assert_eq!(help_result, expected_catalog);

    let completed = native
        .request("command.complete", json!({"prefix":"/cron "}))
        .await
        .unwrap();
    let items = completed["items"].as_array().unwrap();
    assert!(items.iter().any(|item| {
        item["text"] == "/cron pause"
            && item["canonical"] == "/cron pause"
            && item["description"].is_string()
    }));
    let descendants = items
        .iter()
        .filter_map(|item| Some((item["text"].as_str()?, item["canonical"].as_str()?)))
        .collect::<std::collections::BTreeMap<_, _>>();
    let catalog_descendants = catalog["canon"]
        .as_object()
        .unwrap()
        .iter()
        .filter(|(name, _)| name.starts_with("/cron "))
        .map(|(name, canonical)| (name.as_str(), canonical.as_str().unwrap()))
        .collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(descendants, catalog_descendants);

    let added = native
        .request(
            "slash.exec",
            json!({"session_id":sid,"command":"/cron add 0 0 1 1 * -- fixture prompt"}),
        )
        .await
        .unwrap();
    let job_id = added["result"]["job_id"].as_str().unwrap();
    let paused = native
        .request(
            "slash.exec",
            json!({"session_id":sid,"command":format!("/cron pause {job_id}")}),
        )
        .await
        .unwrap();
    assert_eq!(paused["result"]["job_id"], job_id);
    assert_eq!(
        paused["result"]["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|job| job["job_id"] == job_id)
            .unwrap()["enabled"],
        false
    );

    let created = native
        .request("slash.exec", json!({"session_id":sid,"command":"/new"}))
        .await
        .unwrap();
    assert_eq!(created["type"], "exec");
    let target = created["result"]["session_id"].as_str().unwrap().to_owned();

    let renamed = native
        .request(
            "slash.exec",
            json!({"session_id":target,"command":"/title Fixture title"}),
        )
        .await
        .unwrap();
    assert_eq!(renamed["type"], "exec");
    assert_eq!(renamed["result"]["operation"], "rename");
    assert_eq!(renamed["result"]["ok"], true);
    let state = native
        .request("session.resume", json!({"session_id":target}))
        .await
        .unwrap();
    assert_eq!(state["info"]["title"], "Fixture title");

    let retired = native
        .request("slash.exec", json!({"session_id":target,"command":"/hb"}))
        .await
        .unwrap_err();
    assert_eq!(retired.reason(), Some("command_retired"), "{retired:#}");
    assert!(retired.to_string().contains("/loop"), "{retired:#}");

    let disabled_catalog = native.request("commands.catalog", json!({})).await.unwrap();
    assert!(
        !disabled_catalog["commands"]
            .as_object()
            .unwrap()
            .contains_key("/rollback")
    );
    let settings = serde_json::json!({"checkpoints_enabled":true});
    mercury_engine::settings::ProfileSettings::update(dir.path(), settings.as_object().unwrap())
        .unwrap();
    let enabled_catalog = native.request("commands.catalog", json!({})).await.unwrap();
    assert!(
        enabled_catalog["commands"]
            .as_object()
            .unwrap()
            .contains_key("/rollback")
    );
    assert!(
        enabled_catalog["canon"]
            .as_object()
            .unwrap()
            .values()
            .any(|name| name == "/rollback")
    );

    let mode = native
        .request("slash.exec", json!({"command":"/APPROVALS MANUAL"}))
        .await
        .unwrap();
    assert_eq!(mode["result"]["approval_mode"], "manual");
    assert_eq!(
        mercury_engine::settings::ProfileSettings::load(dir.path())
            .unwrap()
            .approval_mode,
        "manual"
    );

    let public = GatewayClient::new(ClientOptions::default());
    public
        .connect_native(&owner.origin, &owner.local_token().await.unwrap())
        .await
        .unwrap();
    let public_catalog = public.request("commands.catalog", json!({})).await.unwrap();
    assert!(
        !public_catalog["canon"]
            .as_object()
            .unwrap()
            .contains_key("/cron pause")
    );
    let public_completion = public
        .request("command.complete", json!({"prefix":"/cron "}))
        .await
        .unwrap();
    assert!(
        !public_completion["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["text"] == "/cron pause" || item["canonical"] == "/cron pause")
    );
    let public_denied = public
        .request("slash.exec", json!({"command":"/CRON PAUSE fixture"}))
        .await
        .unwrap_err();
    assert_eq!(
        public_denied.reason(),
        Some("permission_denied"),
        "{public_denied:#}"
    );

    let denied_mode = public
        .request("slash.exec", json!({"command":"/approvals off"}))
        .await
        .unwrap_err();
    assert_eq!(
        denied_mode.reason(),
        Some("permission_denied"),
        "{denied_mode:#}"
    );

    let public_session = public
        .request("session.create", json!({"source":"tui"}))
        .await
        .unwrap();
    let public_sid = public_session["session_id"].as_str().unwrap();
    let unattached = public
        .request("slash.exec", json!({"session_id":target,"command":"/CTX"}))
        .await
        .unwrap_err();
    assert_eq!(unattached.reason(), Some("not_attached"), "{unattached:#}");
    let context = public
        .request(
            "slash.exec",
            json!({"session_id":public_sid,"command":"/CTX"}),
        )
        .await
        .unwrap();
    assert_eq!(context["type"], "exec");

    public.close();
    native.close();
    owner.stop().await.unwrap();
}

#[tokio::test]
async fn bundled_owner_has_teams_before_oauth_enrollment() {
    let dir = tempfile::tempdir().unwrap();
    let _gateway = launch(dir.path());
    let owner = ready(dir.path()).await;
    let client = GatewayClient::new(ClientOptions::default());
    owner.connect(&client).await.unwrap();

    let status = client.request("teams.status", json!({})).await.unwrap();
    assert_eq!(status["initialized"], false);
    let error = client
        .request("teams.initialize", json!({}))
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "Set up the Mercury OAuth owner first");
    assert!(!dir.path().join("governance.sqlite3").exists());

    client.close();
    owner.stop().await.unwrap();
}

#[tokio::test]
async fn bundled_gateway_host_registers_teams_and_core_host_omits_it_from_discovery() {
    let teams_methods = [
        "teams.status",
        "teams.initialize",
        "teams.policy",
        "teams.pending",
        "teams.apply",
        "teams.audit",
    ];

    // 1. Bundled GatewayHost registers Teams consistently with Gateway::start and CLI owner::serve.
    let fresh = tempfile::tempdir().unwrap();
    let host = mercury_gateway::GatewayHost::bind("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let mut cfg = mercury_gateway::GatewayConfig::new("bundled-host-token", Default::default());
    cfg.library_root = fresh.path().to_path_buf();
    let owner = host.start_profile(cfg).await.unwrap();
    let client = GatewayClient::new(ClientOptions::default());
    owner.connect(&client).await.unwrap();

    let discovered = client.request("rpc.discover", json!({})).await.unwrap();
    let methods: Vec<&str> = discovered["methods"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for method in teams_methods {
        assert!(methods.contains(&method), "bundled GatewayHost must advertise {method}");
    }
    let status = client.request("teams.status", json!({})).await.unwrap();
    assert_eq!(status["initialized"], false);
    let error = client
        .request("teams.initialize", json!({}))
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "Set up the Mercury OAuth owner first");
    assert!(!fresh.path().join("governance.sqlite3").exists());
    client.close();
    host.shutdown().await.unwrap();

    // 2. Core-only GatewayHost (without Teams) omits Teams methods from discovery and refuses governed profiles.
    let core_fresh = tempfile::tempdir().unwrap();
    let core_host = mercury_gateway_core::GatewayHost::bind("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let mut core_cfg = mercury_gateway_core::GatewayConfig::new("core-host-token", Default::default());
    core_cfg.library_root = core_fresh.path().to_path_buf();
    let core_owner = core_host.start_profile(core_cfg).await.unwrap();
    let core_client = GatewayClient::new(ClientOptions::default());
    core_owner.connect(&core_client).await.unwrap();

    let core_discovered = core_client.request("rpc.discover", json!({})).await.unwrap();
    let core_methods: Vec<&str> = core_discovered["methods"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(core_methods.contains(&"ping"));
    for method in teams_methods {
        assert!(!core_methods.contains(&method), "core-only host must not advertise {method}");
    }
    core_client.close();

    let governed = tempfile::tempdir().unwrap();
    std::fs::write(governed.path().join("governance.sqlite3"), b"existing-policy").unwrap();
    let mut governed_cfg = mercury_gateway_core::GatewayConfig::new("governed-token", Default::default());
    governed_cfg.library_root = governed.path().to_path_buf();
    let refused = core_host
        .start_profile(governed_cfg)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        refused.contains("Open this profile using a build that includes Teams"),
        "unexpected error: {refused}",
    );
    core_host.shutdown().await.unwrap();
}

#[tokio::test]
async fn private_catalog_controls_coordinate_viewers_and_preserve_user_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let _gateway = launch(dir.path());
    let owner = ready(dir.path()).await;
    let client = GatewayClient::new(ClientOptions::default());
    owner.connect(&client).await.unwrap();
    let id = client.request("session.create",json!({})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    let workspace = dir.path().join("sessions").join(&id).join("workspace");
    std::fs::write(workspace.join("keep.txt"),"user data").unwrap();

    let web = GatewayClient::new(ClientOptions::default());
    web.connect_native(&owner.origin,&owner.local_token().await.unwrap()).await.unwrap();
    assert!(web.request("catalog.session.set",json!({"session_id":id,"archived":true})).await.is_err());
    let flags=client.request("catalog.session.set",json!({"session_id":id,"archived":true,"pinned":true})).await.unwrap();
    assert_eq!(flags["session"]["archived"],true);
    assert_eq!(flags["session"]["pinned"],true);
    assert!(client.request("catalog.session.delete",json!({"session_id":id})).await.is_err());
    client.request("catalog.session.set",json!({"session_id":id,"archived":false})).await.unwrap();
    client.request("session.close",json!({"session_id":id})).await.unwrap();
    assert!(client.request("catalog.session.delete",json!({"session_id":id})).await.is_err());
    client.request("catalog.session.set",json!({"session_id":id,"archived":true})).await.unwrap();
    for _ in 0..2 {
        assert_eq!(client.request("catalog.session.delete",json!({"session_id":id})).await.unwrap()["deleted"],true);
    }
    assert_eq!(std::fs::read(dir.path().join("retained-workspaces").join(&id).join("keep.txt")).unwrap(),b"user data");
    web.close(); client.close(); owner.stop().await.unwrap();
}

fn seed_search_chat(
    library: &mercury_library::Library,
    project_id: &str,
    title: &str,
    archived: bool,
    prompt: &str,
    assistant: &str,
    tool_result: &str,
) -> String {
    let session = library.create_session(Some(project_id), Some(title)).unwrap();
    let mut history = mercury_engine::History::default();
    history.turns.push(mercury_engine::Turn { message_times: vec![],
        attachments: Vec::new(),
        prompt: prompt.to_owned(),
        context: String::new(),
        model: "fixture".into(),
        entries: vec![
            mercury_engine::Entry::Assistant {
                continuation: None,
                text: assistant.to_owned(),
                calls: Vec::new(),
            },
            mercury_engine::Entry::Tool {
                content: None,
                id: "fixture-tool".into(),
                name: "fixture_tool".into(),
                approved: true,
                result: tool_result.to_owned(),
            },
        ],
        status: mercury_engine::Status::Complete,
    });
    mercury_engine::restore_conversation(
        &session.directory,
        serde_json::to_value(&history).unwrap(),
    )
    .unwrap();
    library.touch_session(&session.id).unwrap();
    if archived {
        library.set_archived(&session.id, true).unwrap();
    }
    session.id
}

#[tokio::test]
async fn native_history_search_is_profile_scoped_filtered_and_rebuildable() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let profile_root = root.join("profiles").join("work");
    std::fs::create_dir_all(&profile_root).unwrap();

    let library = mercury_library::Library::open(root).unwrap();
    let project_one_path = root.join("project-one");
    let project_two_path = root.join("project-two");
    std::fs::create_dir_all(&project_one_path).unwrap();
    std::fs::create_dir_all(&project_two_path).unwrap();
    let project_one = library
        .create_project(&project_one_path, Some("Project One"), false)
        .unwrap();
    let project_two = library
        .create_project(&project_two_path, Some("Project Two"), false)
        .unwrap();
    let first_active = seed_search_chat(
        &library,
        &project_one.id,
        "Active project one",
        false,
        "opal comet appears in the user prompt",
        "The assistant confirms opal comet",
        "cobalt wrench tool output",
    );
    let second_active = seed_search_chat(
        &library,
        &project_two.id,
        "Active project two",
        false,
        "opal comet in another project",
        "The second assistant confirms opal comet",
        "different tool output",
    );
    let archived = seed_search_chat(
        &library,
        &project_one.id,
        "Archived project one",
        true,
        "opal comet in archived prompt",
        "Archived assistant confirms opal comet",
        "archived tool output",
    );
    let bot = library.create_bot("Hidden Search Bot", "", "", "").unwrap();
    let bot_chat = library.bot_chat(&bot.name).unwrap();
    let mut bot_history = mercury_engine::History::default();
    bot_history.turns.push(mercury_engine::Turn { message_times: vec![],
        attachments: Vec::new(),
        prompt: "moonstone finch hidden bot marker".into(),
        context: String::new(),
        model: "fixture".into(),
        entries: Vec::new(),
        status: mercury_engine::Status::Complete,
    });
    mercury_engine::restore_conversation(
        &bot_chat.directory,
        serde_json::to_value(&bot_history).unwrap(),
    )
    .unwrap();
    library.touch_session(&bot_chat.id).unwrap();

    let other_library = mercury_library::Library::open(&profile_root).unwrap();
    let other_workspace_path = profile_root.join("workspace");
    std::fs::create_dir_all(&other_workspace_path).unwrap();
    let other_project = other_library
        .create_project(&other_workspace_path, Some("Other profile"), false)
        .unwrap();
    let other_session = seed_search_chat(
        &other_library,
        &other_project.id,
        "Other profile only",
        false,
        "opal comet belongs to another profile",
        "Other profile assistant text",
        "other profile tool output",
    );

    let mut primary_process = launch(root);
    let mut secondary_process = launch(&profile_root);
    let primary_owner = ready(root).await;
    let secondary_owner = ready(&profile_root).await;
    let client = GatewayClient::new(ClientOptions::default());
    primary_owner.connect(&client).await.unwrap();
    let secondary = GatewayClient::new(ClientOptions::default());
    secondary_owner.connect(&secondary).await.unwrap();
    let secondary_profile = secondary
        .request("runtime.describe", json!({}))
        .await
        .unwrap()["profile_id"]
        .clone();

    let viewer = GatewayClient::new(ClientOptions::default());
    viewer
        .connect_native(&primary_owner.origin, &primary_owner.local_token().await.unwrap())
        .await
        .unwrap();
    let discovery = viewer.request("rpc.discover", json!({})).await.unwrap();
    let methods = discovery["methods"].as_array().unwrap();
    assert!(methods.contains(&json!("session.search")));
    assert!(!methods.contains(&json!("session.search.rebuild")));
    let private = client.request("rpc.discover", json!({})).await.unwrap();
    let private_methods = private["methods"].as_array().unwrap();
    assert!(private_methods.contains(&json!("session.search")));
    assert!(private_methods.contains(&json!("session.search.rebuild")));

    let default_search = viewer
        .request("session.search", json!({"query":"opal comet","limit":1}))
        .await
        .unwrap();
    assert_eq!(default_search["hits"].as_array().unwrap().len(), 1);
    assert_eq!(default_search["next_offset"], 1);
    assert_ne!(default_search["hits"][0]["session_id"], archived);
    assert_ne!(default_search["hits"][0]["session_id"], other_session);

    let scoped = viewer
        .request(
            "session.search",
            json!({"query":"opal comet","project_id":project_one.id,"limit":1}),
        )
        .await
        .unwrap();
    let scoped_hits = scoped["hits"].as_array().unwrap();
    assert_eq!(scoped_hits.len(), 1);
    assert_eq!(scoped["next_offset"], 1);
    assert!(scoped_hits.iter().all(|hit| hit["project_id"] == project_one.id));
    assert!(scoped_hits.iter().all(|hit| hit["session_id"] != archived));
    assert!(scoped_hits.iter().all(|hit| hit["session_id"] != second_active));
    let scoped_second_page = viewer
        .request(
            "session.search",
            json!({"query":"opal comet","project_id":project_one.id,"limit":1,"offset":1}),
        )
        .await
        .unwrap();
    assert_eq!(scoped_second_page["hits"].as_array().unwrap().len(), 1);
    assert!(scoped_second_page["next_offset"].is_null());
    let first_hit = &scoped_hits[0];
    let second_hit = &scoped_second_page["hits"][0];
    assert_eq!(first_hit["session_id"], first_active);
    assert_eq!(second_hit["session_id"], first_active);
    assert_ne!(first_hit["role"], second_hit["role"]);
    assert_ne!(
        (first_hit["turn_index"].clone(), first_hit["message_index"].clone()),
        (second_hit["turn_index"].clone(), second_hit["message_index"].clone()),
    );

    let all_archives = viewer
        .request(
            "session.search",
            json!({"query":"opal comet","project_id":project_one.id,"archive":"all","limit":100}),
        )
        .await
        .unwrap();
    assert_eq!(all_archives["hits"].as_array().unwrap().len(), 4);
    assert!(all_archives["hits"].as_array().unwrap().iter().any(|hit| {
        hit["session_id"] == archived && hit["archived"] == true
    }));

    let default_roles = viewer
        .request("session.search", json!({"query":"cobalt wrench"}))
        .await
        .unwrap();
    assert!(default_roles["hits"].as_array().unwrap().is_empty());
    let tool_role = viewer
        .request(
            "session.search",
            json!({"query":"cobalt wrench","roles":["tool"]}),
        )
        .await
        .unwrap();
    assert_eq!(tool_role["hits"].as_array().unwrap().len(), 1);
    assert_eq!(tool_role["hits"][0]["session_id"], first_active);
    assert_eq!(tool_role["hits"][0]["role"], "tool");
    let hidden_bot = viewer
        .request("session.search", json!({"query":"moonstone finch"}))
        .await
        .unwrap();
    assert!(hidden_bot["hits"].as_array().unwrap().is_empty());

    let denied_rebuild = viewer
        .request("session.search.rebuild", json!({}))
        .await
        .unwrap_err();
    assert_eq!(denied_rebuild.reason(), Some("permission_denied"));
    let denied_profile = viewer
        .request(
            "session.search",
            json!({"query":"opal comet","profile_id":secondary_profile}),
        )
        .await
        .unwrap_err();
    assert_eq!(denied_profile.reason(), Some("unsupported_profile"));
    let rebuild = client
        .request("session.search.rebuild", json!({}))
        .await
        .unwrap();
    assert!(rebuild["indexed_messages"].as_u64().is_some());
    let after_rebuild = viewer
        .request(
            "session.search",
            json!({"query":"opal comet","project_id":project_one.id,"archive":"all","limit":100}),
        )
        .await
        .unwrap();
    assert_eq!(after_rebuild["hits"], all_archives["hits"]);
    assert_eq!(after_rebuild["next_offset"], all_archives["next_offset"]);

    viewer.close();
    secondary.close();
    client.close();
    primary_owner.stop().await.unwrap();
    secondary_owner.stop().await.unwrap();
    primary_process.0.wait().unwrap();
    secondary_process.0.wait().unwrap();

    let mut reopened_process = launch(root);
    let reopened_owner = ready(root).await;
    let reopened = GatewayClient::new(ClientOptions::default());
    reopened_owner.connect(&reopened).await.unwrap();
    let after_reopen = reopened
        .request(
            "session.search",
            json!({"query":"opal comet","project_id":project_one.id,"archive":"all","limit":100}),
        )
        .await
        .unwrap();
    assert_eq!(after_reopen["hits"], all_archives["hits"]);
    assert_eq!(after_reopen["next_offset"], all_archives["next_offset"]);

    reopened.close();
    reopened_owner.stop().await.unwrap();
    reopened_process.0.wait().unwrap();
}

#[tokio::test]
async fn a_dragged_pin_moves_before_its_target_or_to_the_end() {
    let dir = tempfile::tempdir().unwrap();
    let _gateway = launch(dir.path());
    let owner = ready(dir.path()).await;
    let client = GatewayClient::new(ClientOptions::default());
    owner.connect(&client).await.unwrap();
    let mut ids = Vec::new();
    for _ in 0..3 {
        let id = client.request("session.create",json!({})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
        client.request("catalog.session.set",json!({"session_id":id,"pinned":true})).await.unwrap();
        ids.push(id);
    }
    let moved = client.request("catalog.session.move_pin",json!({"session_id":ids[2],"before_session_id":ids[0]})).await.unwrap();
    assert_eq!(moved["moved"],ids[2]);
    let pinned = || mercury_library::Library::open(dir.path()).unwrap()
        .list_sessions(&mercury_library::SessionQuery{pinned:Some(true),..Default::default()}).unwrap()
        .into_iter().map(|s|s.id).collect::<Vec<_>>();
    assert_eq!(pinned(),[ids[2].clone(),ids[0].clone(),ids[1].clone()]);
    // No target is the end of the list.
    client.request("catalog.session.move_pin",json!({"session_id":ids[2]})).await.unwrap();
    assert_eq!(pinned(),ids);
    let loose = client.request("session.create",json!({})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    assert!(client.request("catalog.session.move_pin",json!({"session_id":ids[0],"before_session_id":loose})).await.is_err());
    assert!(client.request("catalog.session.move_pin",json!({"before_session_id":ids[0]})).await.is_err());
    client.close(); owner.stop().await.unwrap();
}

#[tokio::test]
async fn the_free_tier_answers_from_local_state_and_only_its_owner_changes_it() {
    let dir = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let _gateway = Process(Command::new(env!("CARGO_BIN_EXE_mercury-gateway"))
        .args(["gateway", "run", "--ephemeral-token", "--port", "0", "--data-dir"]).arg(dir.path())
        .env("MERCURY_DATA_DIR", data.path())
        .env("MERCURY_BASE_URL","http://127.0.0.1:1/v1").env("MERCURY_MODEL","owner-test").env_remove("MERCURY_API_KEY")
        .stdin(Stdio::null()).stdout(Stdio::null()).spawn().unwrap());
    let owner = ready(dir.path()).await;
    let client = GatewayClient::new(ClientOptions::default());
    owner.connect(&client).await.unwrap();
    let methods = client.request("rpc.discover", json!({})).await.unwrap()["methods"].clone();
    for method in ["status", "provision", "ack_notice", "challenge_result"] {
        assert!(methods.as_array().unwrap().contains(&json!(format!("free_tier.{method}"))));
    }
    // Another provider carries inference, so the trial is neither on nor claimable, and asking for it
    // sends nothing anywhere.
    let status = client.request("free_tier.status", json!({})).await.unwrap();
    assert_eq!(status, json!({"has_guest":false,"enabled":false,"available":false,"notice_pending":false,"model":"nous/welcome","label":"Nous · free tier"}));
    assert_eq!(client.request("free_tier.provision", json!({})).await.unwrap(), json!({"has_guest":false,"enabled":false}));
    assert_eq!(client.request("free_tier.ack_notice", json!({})).await.unwrap(), json!({"acked":false}));
    assert_eq!(client.request("free_tier.challenge_result", json!({"url":"https://portal.nousresearch.com/c","outcome":"passed"})).await.unwrap(), json!({"accepted":false}));
    let written: Vec<_> = std::fs::read_dir(data.path()).unwrap().map(|entry| entry.unwrap().file_name()).collect();
    assert!(written.iter().all(|name| !name.to_string_lossy().contains("guest") && !name.to_string_lossy().contains("free-tier")), "free tier wrote {written:?}");

    let web = GatewayClient::new(ClientOptions::default());
    web.connect_native(&owner.origin, &owner.local_token().await.unwrap()).await.unwrap();
    assert_eq!(web.request("free_tier.status", json!({})).await.unwrap()["model"], "nous/welcome");
    for method in ["free_tier.provision", "free_tier.ack_notice"] {
        assert!(web.request(method, json!({})).await.is_err(), "{method} is the owner's");
    }
    web.close(); client.close(); owner.stop().await.unwrap();
}

#[tokio::test]
async fn competing_processes_converge_and_secondary_profile_is_isolated() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut first = launch(root);
    let mut second = launch(root);
    let primary = ready(root).await;
    let client = GatewayClient::new(ClientOptions::default());
    primary.connect(&client).await.unwrap();
    let identity = client.request("runtime.describe", json!({})).await.unwrap();
    assert_eq!(identity["profile_id"], owner::profile_id(root).unwrap());
    client.close();
    let named = root.join("profiles").join("work");
    std::fs::create_dir_all(&named).unwrap();
    let mut third = launch(&named);
    let work = ready(&named).await;
    assert_ne!(primary.origin, work.origin);
    let client = GatewayClient::new(ClientOptions::default());
    work.connect(&client).await.unwrap();
    let response = client.request("runtime.describe", json!({})).await.unwrap();
    assert_eq!(response["profile_id"], owner::profile_id(&named).unwrap());
    assert_ne!(response["instance_id"], identity["instance_id"]);
    let created = client.request("session.create", json!({"request_id":"profile-bound-chat","source":"gui"})).await.unwrap();
    let sid = &created["session_id"];
    client.request("session.resume", json!({"session_id":sid})).await.unwrap();
    let receipt = client.request("prompt.submit",json!({"session_id":sid,"submission_id":"profile-bound-turn","text":"hello","queued":true})).await.unwrap();
    assert_eq!(receipt["ref"]["profile_id"],response["profile_id"]);
    let persisted = client.request("prompt.receipt",json!({"session_id":sid,"ref":receipt["ref"],"admission_id":receipt["admission_id"]})).await.unwrap();
    assert_eq!(persisted["ref"],receipt["ref"]);
    assert_eq!(receipt["authority_epoch"],response["authority_epoch"]);
    assert_eq!(persisted["authority_epoch"],response["authority_epoch"]);
    assert!(
        client
            .request(
                "session.list",
                json!({"ref":{"profile_id":identity["profile_id"]}})
            )
            .await
            .is_err()
    );
    assert!(
        client
            .request("session.list", json!({"profile_id":identity["profile_id"]}))
            .await
            .is_err()
    );
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if first.0.try_wait().unwrap().is_some() || second.0.try_wait().unwrap().is_some() {
            break;
        }
        assert!(Instant::now() < deadline, "duplicate owner still running");
        sleep(Duration::from_millis(50)).await;
    }
    assert!(first.0.try_wait().unwrap().is_none() ^ second.0.try_wait().unwrap().is_none());
    primary.stop().await.unwrap();
    assert!(owner::discover(root).await.unwrap().is_none());
    assert!(third.0.try_wait().unwrap().is_none());
    first.0.wait().unwrap();
    second.0.wait().unwrap();
    let _restarted = launch(root);
    let restarted = ready(root).await;
    let restored = GatewayClient::new(ClientOptions::default());
    restarted.connect(&restored).await.unwrap();
    let new_identity = restored.request("runtime.describe", json!({})).await.unwrap();
    assert_eq!(new_identity["profile_id"], identity["profile_id"]);
    assert_ne!(new_identity["instance_id"], identity["instance_id"]);
    assert!(new_identity["authority_epoch"].as_u64().unwrap() > identity["authority_epoch"].as_u64().unwrap());
    restored.close();
    restarted.stop().await.unwrap();

    let reconnect = GatewayClient::new(ClientOptions::default());
    ready(&named).await.connect(&reconnect).await.unwrap();
    assert_eq!(
        reconnect
            .request("runtime.describe", json!({}))
            .await
            .unwrap()["instance_id"],
        response["instance_id"]
    );
    client.close();
    reconnect.close();
    work.stop().await.unwrap();
}

#[tokio::test]
async fn private_owner_reports_saved_approval_mode_for_attached_session() {
    use mercury_engine::settings::ProfileSettings;
    use mercury_gateway::client::ClientMessage;

    let dir = tempfile::tempdir().unwrap();
    let _gateway = launch(dir.path());
    let owner = ready(dir.path()).await;
    let client = GatewayClient::new(ClientOptions::default());
    owner.connect(&client).await.unwrap();

    let created = client.request("session.create", json!({"title":"Approval mode"})).await.unwrap();
    let session_id = created["session_id"].as_str().unwrap();
    assert_eq!(created["info"]["approval_mode"], "smart");

    for (mode, title) in [("manual", "Manual mode"), ("off", "Off mode")] {
        let changes = json!({"approval_mode":mode});
        let saved = ProfileSettings::update(dir.path(), changes.as_object().unwrap()).unwrap();
        assert_eq!(saved.approval_mode, mode);

        let info = client.request("session.info", json!({"session_id":session_id})).await.unwrap();
        assert_eq!(info["approval_mode"], mode);

        let snapshot = client.request("session.resume", json!({"session_id":session_id})).await.unwrap();
        assert_eq!(snapshot["info"]["approval_mode"], mode);

        let mut events = client.subscribe();
        client.request("session.mutate", json!({
            "session_id":session_id,
            "request_id":format!("rename-{mode}"),
            "operation":"rename",
            "expected_revision":snapshot["revision"],
            "payload":{"title":title}
        })).await.unwrap();
        let event = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let ClientMessage::Event(event) = events.recv().await.unwrap()
                    && event["type"] == "session.info"
                {
                    break event;
                }
            }
        }).await.unwrap();
        assert_eq!(event["payload"]["approval_mode"], mode);
    }

    client.close();
    owner.stop().await.unwrap();
}

/// The real binary for `root` on an explicit port, with the fixture provider.
fn command(root: &Path, port: u16) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_mercury-gateway"));
    command
        .args(["gateway", "run", "--ephemeral-token", "--port"])
        .arg(port.to_string())
        .arg("--data-dir")
        .arg(root)
        .env("MERCURY_BASE_URL", "http://127.0.0.1:1/v1")
        .env("MERCURY_MODEL", "owner-test")
        .env_remove("MERCURY_API_KEY")
        .stdin(Stdio::null());
    command
}

fn read_announcement(child: &mut Child) -> (String, u16) {
    use std::io::BufRead;
    let stdout = child.stdout.take().expect("piped startup announcement");
    let mut line = String::new();
    std::io::BufReader::new(stdout)
        .read_line(&mut line)
        .unwrap();
    let announced: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
    let origin = announced["http_url"].as_str().unwrap().to_owned();
    let port = origin.rsplit(':').next().unwrap().parse().unwrap();
    (origin, port)
}

#[tokio::test]
async fn a_bind_failure_names_the_address_and_an_unrelated_listener() {
    let directory = tempfile::tempdir().unwrap();
    let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = held.local_addr().unwrap().port();
    let output = command(directory.path(), port).output().unwrap();
    assert!(!output.status.success(), "a held address must fail the startup");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&format!("Could not bind gateway to 127.0.0.1:{port}")),
        "the attempted address is named: {stderr}"
    );
    assert!(stderr.contains("occupied by another process"), "{stderr}");
    assert!(
        !stderr.contains("Mercury gateway for profile"),
        "an unrelated listener is not attributed to a profile: {stderr}"
    );
    assert!(stderr.contains("os error"), "the OS socket error is preserved: {stderr}");
    drop(held);
}

#[test]
fn a_shared_listener_bind_failure_names_the_address() {
    let directory = tempfile::tempdir().unwrap();
    let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = held.local_addr().unwrap().port();
    let output = Command::new(env!("CARGO_BIN_EXE_mercury-gateway"))
        .args(["gateway", "host", "--port"])
        .arg(port.to_string())
        .arg("--profile")
        .arg(directory.path())
        .env("MERCURY_BASE_URL", "http://127.0.0.1:1/v1")
        .env("MERCURY_MODEL", "owner-test")
        .env_remove("MERCURY_API_KEY")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!output.status.success(), "a held address must fail the shared bind");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&format!("Could not bind gateway to 127.0.0.1:{port}")),
        "the attempted address is named: {stderr}"
    );
    assert!(stderr.contains("occupied by another process"), "{stderr}");
    assert!(stderr.contains("os error"), "the OS socket error is preserved: {stderr}");
    drop(held);
}

#[tokio::test]
async fn a_bind_failure_names_the_sibling_owner_and_its_readiness() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("profiles");
    let first = store.join("first");
    let second = store.join("second");
    std::fs::create_dir_all(&first).unwrap();
    std::fs::create_dir_all(&second).unwrap();
    let mut owner = command(&first, 0).stderr(Stdio::null()).stdout(Stdio::piped()).spawn().unwrap();
    let (origin, port) = read_announcement(&mut owner);
    let mut owner = Process(owner);
    // The announcement follows the bound listener; wait until the private owner answers.
    let connection = ready(&first).await;
    assert_eq!(connection.api_base_url(), origin);

    let output = command(&second, port).output().unwrap();
    assert!(!output.status.success(), "the second profile cannot share the address");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&format!("Could not bind gateway to 127.0.0.1:{port}")),
        "the attempted address is named: {stderr}"
    );
    assert!(stderr.contains("Mercury gateway for profile 'first'"), "{stderr}");
    assert!(stderr.contains("state: ready"), "the owner's readiness is shown: {stderr}");
    assert!(stderr.contains(&origin), "the owner's listener is shown: {stderr}");
    assert!(stderr.contains("os error"), "the OS socket error is preserved: {stderr}");

    connection.stop().await.unwrap();
    let _ = owner.0.kill();
    let _ = owner.0.wait();
}

/// The real host command serving named profiles on one shared listener.
fn host_command(homes: &[&Path]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_mercury-gateway"));
    command
        .args(["gateway", "host", "--port", "0"])
        .env("MERCURY_BASE_URL", "http://127.0.0.1:1/v1")
        .env("MERCURY_MODEL", "owner-test")
        .env_remove("MERCURY_API_KEY")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for home in homes {
        command.arg("--profile").arg(home);
    }
    command
}

#[tokio::test]
async fn a_bind_failure_names_a_named_owner_from_the_default_profile_home() {
    let directory = tempfile::tempdir().unwrap();
    let first = directory.path().join("profiles").join("first");
    std::fs::create_dir_all(&first).unwrap();
    let mut owner = command(&first, 0)
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let (origin, port) = read_announcement(&mut owner);
    let mut owner = Process(owner);
    let connection = ready(&first).await;
    assert_eq!(connection.api_base_url(), origin);

    let output = command(directory.path(), port).output().unwrap();
    assert!(
        !output.status.success(),
        "the default profile cannot share the address of a named owner"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&format!("Could not bind gateway to 127.0.0.1:{port}")),
        "the attempted address is named: {stderr}"
    );
    assert!(
        stderr.contains("Mercury gateway for profile 'first'"),
        "a named owner in the default home's own store is named: {stderr}"
    );
    assert!(stderr.contains("state: ready"), "{stderr}");
    assert!(stderr.contains(&origin), "the owner's listener is shown: {stderr}");

    connection.stop().await.unwrap();
    let _ = owner.0.kill();
    let _ = owner.0.wait();
}

#[tokio::test]
async fn a_shared_host_listener_is_named_with_what_releases_it() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("profiles");
    let first = store.join("first");
    let second = store.join("second");
    let third = store.join("third");
    for home in [&first, &second, &third] {
        std::fs::create_dir_all(home).unwrap();
    }
    let mut host = host_command(&[&first, &second]).spawn().unwrap();
    let (origin, port) = read_announcement(&mut host);
    let host = Process(host);
    let first_owner = ready(&first).await;
    assert!(
        first_owner.api_base_url().starts_with(&origin),
        "a mounted profile is served by the host's listener: {}",
        first_owner.api_base_url()
    );

    let output = command(&third, port).output().unwrap();
    assert!(!output.status.success(), "the host keeps the listener");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("the address is held by the shared gateway host"),
        "a mounted profile's listener belongs to the host: {stderr}"
    );
    assert!(stderr.contains("profile 'first'"), "{stderr}");
    assert!(
        stderr.contains("stop the `gateway host` process"),
        "the operator is told what releases the host's listener: {stderr}"
    );
    assert!(
        !stderr.contains("Stop or drain that owner"),
        "draining a mounted profile cannot release the host's listener: {stderr}"
    );

    // The same address is still held by the host after the named profile drains,
    // so the diagnostic must keep naming the host rather than the next profile.
    first_owner.drain(Duration::from_secs(1)).await.unwrap();
    let output = command(&third, port).output().unwrap();
    assert!(!output.status.success(), "the drained host still keeps the listener");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("the address is held by the shared gateway host"),
        "a drain does not turn the shared listener into a stoppable owner: {stderr}"
    );
    assert!(
        stderr.contains("profile 'second'"),
        "the remaining mounted profile is named: {stderr}"
    );
    assert!(
        stderr.contains("stop the `gateway host` process"),
        "the release advice survives the drain: {stderr}"
    );

    drop(host);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_wildcard_bind_failure_names_the_owner_through_gateway_startup() {
    let directory = tempfile::tempdir().unwrap();
    let store = directory.path().join("profiles");
    let first = store.join("first");
    let second = store.join("second");
    std::fs::create_dir_all(&first).unwrap();
    std::fs::create_dir_all(&second).unwrap();

    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["127.0.0.1".into(), "localhost".into()]).unwrap();
    let cert_path = directory.path().join("tls-cert.pem");
    let key_path = directory.path().join("tls-key.pem");
    std::fs::write(&cert_path, cert.pem()).unwrap();
    std::fs::write(&key_path, signing_key.serialize_pem()).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    let mut owner = command(&first, 0)
        .args(["--host", "0.0.0.0", "--allow-remote", "--tls-cert"])
        .arg(&cert_path)
        .arg("--tls-key")
        .arg(&key_path)
        .env(
            "MERCURY_DASHBOARD_SESSION_TOKEN",
            "wildcard-bind-fixture-token-0123456789",
        )
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let (origin, port) = read_announcement(&mut owner);
    let mut owner = Process(owner);
    let connection = ready(&first).await;
    assert_eq!(connection.api_base_url(), origin);

    let output = command(&second, port)
        .args(["--host", "127.0.0.2"])
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "a wildcard listener on Linux must reject a second loopback bind on its port"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&format!("Could not bind gateway to 127.0.0.2:{port}")),
        "the attempted address is named: {stderr}"
    );
    assert!(stderr.contains("Mercury gateway for profile 'first'"), "{stderr}");
    assert!(stderr.contains("state: ready"), "{stderr}");
    assert!(stderr.contains(&origin), "the owner's listener is shown: {stderr}");
    assert!(stderr.contains("os error"), "the OS socket error is preserved: {stderr}");

    connection.stop().await.unwrap();
    let _ = owner.0.kill();
    let _ = owner.0.wait();
}
