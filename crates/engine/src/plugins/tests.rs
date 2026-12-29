use super::*;

#[test]
fn model_provider_manifest_is_inspected_before_python_installation() {
    let root = tempfile::tempdir().unwrap();
    let yaml = "name: claude-subscription-directsdk-experimental\nkind: model-provider\nmanifest_version: 2\nversion: 0.5.12\nexternal_dependencies: [never-run]\n";
    fs::write(root.path().join("plugin.yaml"), yaml).unwrap();
    fs::write(root.path().join("__init__.py"), "raise RuntimeError").unwrap();
    let header = crate::model_provider::Manifest::discover(yaml).unwrap().unwrap();
    assert_eq!(header.version, "0.5.12");
    assert_eq!(header.name, "claude-subscription-directsdk-experimental");
    let error = read_package(root.path()).err().unwrap().to_string();
    assert_eq!(error, crate::model_provider::DIRECTSDK_NOTICE);
    assert!(crate::model_provider::Manifest::discover(&yaml.replace("version: 2", "version: 3")).is_err());
    assert!(crate::model_provider::Manifest::discover("kind: exclusive\n").unwrap().is_none());
}

#[test]
fn a_package_the_host_cannot_receive_fails_the_install() {
    let dir = tempfile::tempdir().unwrap();
    assert!(install_python_dependencies(dir.path(), &["invalid\0package".into()]).is_err());
}

#[test]
fn the_legacy_bridge_runs_in_the_profile_that_opened_it() {
    let config = vec![("PLUGIN_SETTING".to_owned(), "1".to_owned())];
    let env = bridge_env(Path::new("/p/plugins/x"), Path::new("/p/plugin-data/x"), &config, (Path::new("/p"), "work"));
    let get = |key: &str| env.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
    assert_eq!((get("HERMES_HOME"), get("HERMES_PROFILE_NAME")), (Some("/p"), Some("work")));
    assert_eq!(get("PLUGIN_SETTING"), Some("1"));
}

#[test]
fn servers_from_two_plugins_never_share_a_tool_prefix() {
    let mut taken = std::collections::BTreeSet::new();
    let first = unique_prefix(&mut taken, "issues", "github");
    let second = unique_prefix(&mut taken, "reviews", "github");
    let long = unique_prefix(&mut taken, "a", "a-very-long-server-name-one");
    let truncated = unique_prefix(&mut taken, "b", "a-very-long-server-name-two");
    assert_eq!(first, "mcp_github", "the first keeps the usual name");
    assert_ne!(first, second);
    assert_ne!(long, truncated, "names cut to the same 20 characters still differ");
    // A Python plugin named like a server keeps its prefix; the server takes another.
    let mut taken = std::collections::BTreeSet::from([prefix("github")]);
    assert_ne!(unique_prefix(&mut taken, "issues", "github"), prefix("github"));
}

#[cfg(unix)]
#[test]
fn a_failed_update_copy_leaves_the_installed_plugin_working() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let (installed, update) = (dir.path().join("plugins/notes"), dir.path().join("update"));
    fs::create_dir_all(&installed).unwrap();
    fs::write(installed.join("plugin.json"), "working").unwrap();
    fs::create_dir(&update).unwrap();
    fs::write(update.join("plugin.json"), "new").unwrap();
    fs::write(update.join("unreadable.py"), "x").unwrap();
    let replace = || {
        let checkout = stage_tree(&update, installed.parent().unwrap())?;
        replace_tree(checkout.path(), &installed)
    };
    fs::set_permissions(update.join("unreadable.py"), fs::Permissions::from_mode(0o000)).unwrap();
    assert!(replace().is_err());
    assert_eq!(fs::read_to_string(installed.join("plugin.json")).unwrap(), "working");
    assert_eq!(fs::read_dir(dir.path().join("plugins")).unwrap().count(), 1, "no staging copy is left");

    fs::set_permissions(update.join("unreadable.py"), fs::Permissions::from_mode(0o644)).unwrap();
    // Publishing fails after the swap (here the update is dropped): the working copy comes back.
    drop(replace().unwrap());
    assert_eq!(fs::read_to_string(installed.join("plugin.json")).unwrap(), "working");
    assert_eq!(fs::read_dir(dir.path().join("plugins")).unwrap().count(), 1);
    replace().unwrap().keep();
    assert_eq!(fs::read_to_string(installed.join("plugin.json")).unwrap(), "new");
    assert_eq!(fs::read_dir(dir.path().join("plugins")).unwrap().count(), 1);
}

#[cfg(unix)]
#[test]
fn installation_guards_unlock_while_duplicate_file_references_remain_open() {
    let fixture = tempfile::tempdir().unwrap();
    fs::create_dir(dir(fixture.path())).unwrap();
    let writer = lock_installation(fixture.path()).unwrap();
    let _writer_reference = writer.0.try_clone().unwrap();
    assert!(lock_plugin_startup(fixture.path()).is_err());
    assert!(lock_installation(fixture.path()).is_err());
    drop(writer);

    let first = lock_plugin_startup(fixture.path()).unwrap();
    let _reader_reference = first.0.try_clone().unwrap();
    let second = lock_plugin_startup(fixture.path()).unwrap();
    assert!(lock_installation(fixture.path()).is_err());
    drop(first);
    assert!(lock_installation(fixture.path()).is_err());
    drop(second);
    let _writer = lock_installation(fixture.path()).unwrap();
}

#[test]
fn a_released_fence_frees_the_profile_even_while_another_handle_shares_it() {
    let fixture = tempfile::tempdir().unwrap();
    let home = fixture.path().join("profiles/work");
    fs::create_dir_all(&home).unwrap();
    let deleting = lock_profile_plugin_deletion(&home).unwrap().unwrap();
    // A program being started shares open files until it runs.
    let shared_by_child = deleting.0.try_clone().unwrap();
    drop(deleting);
    assert!(lock_profile_plugin_install(&home).is_ok(), "the fence is released when dropped");
    drop(shared_by_child);
}

#[test]
fn profile_deletion_and_nested_bot_install_share_canonical_fences() {
    let fixture = tempfile::tempdir().unwrap();
    let home = fixture.path().join("profiles/work");
    let bot = home.join("profiles/bot");
    fs::create_dir_all(&bot).unwrap();
    let home = home.canonicalize().unwrap();
    let bot = bot.canonicalize().unwrap();
    let alias = bot.join("..").join("bot");
    let installation = lock_profile_plugin_install(&alias.canonicalize().unwrap()).unwrap();
    assert!(lock_profile_plugin_deletion(&alias).is_err());
    assert!(lock_profile_plugin_deletion(&home).is_err());
    drop(installation);

    let deleting = lock_profile_plugin_deletion(&home).unwrap().unwrap();
    assert!(lock_profile_plugin_install(&bot).is_err());
    assert!(!bot.join("plugins").exists());

    // A second installer may have canonicalized this name before deletion
    // but must not recreate it after the deletion fence is released.
    let empty_profile = fixture.path().join("profiles/empty");
    fs::create_dir(&empty_profile).unwrap();
    let empty_profile = empty_profile.canonicalize().unwrap();
    fs::remove_dir(&empty_profile).unwrap();
    assert!(lock_profile_plugin_install(&empty_profile).is_err());
    assert!(!empty_profile.exists());
    let retry = lock_profile_plugin_deletion(&empty_profile).unwrap().unwrap();
    assert!(lock_profile_plugin_deletion(&empty_profile).is_err());
    drop(retry);
    assert!(!empty_profile.exists());
    drop(deleting);
}

#[test]
fn python_updates_stage_a_new_package_generation_without_touching_loaded_files() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("profile");
    let source = fixture.path().join("checkout");
    fs::create_dir_all(&source).unwrap();
    fs::write(source.join("plugin.yaml"), "name: fixture\npython_dependencies: [local-fixture]\n").unwrap();
    fs::write(source.join("__init__.py"), "new checkout").unwrap();

    let data = root.join("plugin-data/fixture");
    let legacy = data.join(python_packages::LEGACY);
    fs::create_dir_all(&legacy).unwrap();
    fs::write(data.join("config.json"), r#"{"keep":true}"#).unwrap();
    let native = legacy.join("native.pyd");
    fs::write(&native, "old native image").unwrap();
    let installed_checkout = dir(&root).join("fixture");
    fs::create_dir_all(&installed_checkout).unwrap();
    fs::write(installed_checkout.join("__init__.py"), "old checkout").unwrap();
    let old = Installed {
        name: "fixture".into(),
        enabled: true,
        servers: vec!["python".into()],
        revision: 3,
        ..Default::default()
    };
    save(&root, &[old.clone()]).unwrap();
    let reopened = installed(&root).unwrap().remove(0);
    assert_eq!(reopened.python_package_generation, None);
    assert_eq!(python_packages::selected(&data, None).unwrap(), legacy);

    // Windows denies writes and deletion while this synthetic native
    // image is open, like a .pyd mapped by another process.
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(0);
    }
    let held = options.open(&native).unwrap();
    #[cfg(windows)]
    assert!(fs::OpenOptions::new().write(true).open(&native).is_err());

    let entry = CatalogEntry {
        name: "fixture".into(), sha: "a".repeat(40),
        repo: "https://example.test/fixtures/plugins".into(), ..Default::default()
    };
    write_policy(&root, &PluginPolicy {
        dependency_approvals: vec![DependencyApproval {
            name: entry.name.clone(),
            source: PluginSource::from_catalog(&entry).unwrap(),
            requirements: vec!["local-fixture".into()],
        }],
        ..Default::default()
    }).unwrap();
    let mut failed_stage = PathBuf::new();
    let result = install_checkout(&root, &entry, &source, None, |stage, _| {
        failed_stage = stage.to_owned();
        fs::write(stage.join("native.pyd"), "partial install")?;
        bail!("synthetic dependency failure")
    });
    assert!(result.is_err());
    assert!(!failed_stage.exists());
    assert_eq!(installed(&root).unwrap(), vec![old]);
    assert_eq!(fs::read_to_string(installed_checkout.join("__init__.py")).unwrap(), "old checkout");

    let missing = install_checkout(&root, &entry, &source, None, |stage, _| {
        fs::remove_dir(stage)?;
        Ok(())
    });
    assert!(missing.is_err());
    assert_eq!(installed(&root).unwrap()[0].revision, 3);
    assert_eq!(fs::read_to_string(installed_checkout.join("__init__.py")).unwrap(), "old checkout");

    let first = std::thread::scope(|threads| {
        let startup = lock_plugin_startup(&root).unwrap();
        let (staged, stage_ready) = std::sync::mpsc::channel();
        let (finished, published) = std::sync::mpsc::channel();
        let (root, entry, source, legacy) = (&root, &entry, &source, &legacy);
        let installer = threads.spawn(move || {
            let result = install_checkout(root, entry, source, None, |stage, requirements| {
                assert_eq!(requirements, ["local-fixture"]);
                assert_ne!(stage, legacy);
                fs::write(stage.join("native.pyd"), "new native image")?;
                staged.send(()).unwrap();
                Ok(())
            });
            finished.send(result).unwrap();
        });
        stage_ready.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        assert!(matches!(
            published.recv_timeout(std::time::Duration::from_millis(100)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        drop(startup);
        let first = published.recv_timeout(std::time::Duration::from_secs(5)).unwrap().unwrap();
        installer.join().unwrap();
        first
    });
    assert_eq!(first.revision, 4);
    assert_eq!(installed(&root).unwrap(), vec![first.clone()]);
    let first_path = python_packages::selected(&data, first.python_package_generation.as_deref()).unwrap();
    assert_eq!(fs::read_to_string(first_path.join("native.pyd")).unwrap(), "new native image");
    drop(held);
    assert_eq!(fs::read_to_string(&native).unwrap(), "old native image");

    let held = options.open(first_path.join("native.pyd")).unwrap();
    fs::write(source.join("plugin.yaml"), "name: fixture\n").unwrap();
    let second_entry = CatalogEntry { sha: "b".repeat(40), ..entry };
    let second = install_checkout(&root, &second_entry, &source, None, |_, _| {
        panic!("a plugin without dependencies does not run the package installer")
    }).unwrap();
    let second_path = python_packages::selected(&data, second.python_package_generation.as_deref()).unwrap();
    assert_ne!(second_path, first_path);
    assert_eq!(fs::read_dir(second_path).unwrap().count(), 0);
    assert!(first_path.is_dir());
    assert_eq!(config(&root, "fixture")["keep"], true);
    drop(held);
    assert_eq!(fs::read_to_string(first_path.join("native.pyd")).unwrap(), "new native image");
    assert!(python_packages::selected(&data, Some("../python-packages")).is_err());
    assert!(python_packages::selected(&data, Some("generation-0000000000000000")).is_err());
}

#[test]
fn reads_agent_plugin_packages_and_python_ones() {
    let dir = tempfile::tempdir().unwrap();
    let pkg = dir.path().join("pkg");
    fs::create_dir_all(pkg.join("skills/safe-tx")).unwrap();
    fs::write(pkg.join("plugin.json"), format!(r#"{{"$schema":"{PLUGIN_SCHEMA}","name":"aave-mcp","version":"1.0.0","description":"Aave"}}"#)).unwrap();
    fs::write(pkg.join("skills/safe-tx/SKILL.md"), "---\nname: safe-tx\ndescription: Safe transactions\n---\nBody").unwrap();
    fs::write(pkg.join("mcp.json"), format!(r#"{{"$schema":"{MCP_SCHEMA}","mcpServers":{{"aave":{{"type":"streamable-http","url":"https://mcp.aave.com"}},"local":{{"type":"stdio","command":"./bin/server","args":["${{PLUGIN_DATA}}"]}},"old":{{"type":"sse","url":"https://x"}}}}}}"#)).unwrap();
    let package = read_package(&pkg).unwrap();
    assert_eq!(package.name, "aave-mcp");
    assert_eq!(package.skills[0].0, "safe-tx");
    assert_eq!(package.servers.keys().collect::<Vec<_>>(), ["aave", "local"], "sse is not portable");
    // Commands must be bare or package-relative.
    fs::write(pkg.join("mcp.json"), r#"{"mcpServers":{"x":{"type":"stdio","command":"/bin/sh"}}}"#).unwrap();
    assert!(read_package(&pkg).is_err());
    let py = dir.path().join("py");
    fs::create_dir_all(&py).unwrap();
    fs::write(py.join("plugin.yaml"), "name: hello_py\nversion: 0.2.0\n").unwrap();
    assert!(format!("{:#}", read_package(&py).err().unwrap()).contains("__init__.py"));
    fs::write(py.join("__init__.py"), "def register(ctx): pass\n").unwrap();
    let package = read_package(&py).unwrap();
    assert_eq!((package.name.as_str(), package.version.as_str()), ("hello_py", "0.2.0"));
    assert_eq!(package.servers.keys().collect::<Vec<_>>(), ["python"]);
    assert!(inside(&pkg, "../etc").is_none() && inside(&pkg, "/etc").is_none() && inside(&pkg, "plugins/mcp").is_some());
    assert!(!valid_name("../x") && valid_name("aave-mcp"));
    assert!(valid_name("hermes_otel") && !valid_name("_hidden") && !valid_name("Hermes_Otel"));
}
#[test]
fn installing_rejects_a_missing_catalog_name() {
    let profile = tempfile::tempdir().unwrap();
    let error = install(profile.path(), &CatalogEntry::default()).unwrap_err();
    assert!(error.to_string().contains("plugin name is not valid"), "{error}");
}

#[test]
fn a_review_requires_a_successful_pinned_checkout() {
    let staging = tempfile::tempdir().unwrap();
    let mut entry = CatalogEntry {
        name: "fixture".into(), repo: "https://example.test/plugins".into(),
        sha: "a".repeat(40), ..Default::default()
    };
    let pin = PluginSource::from_catalog(&entry).unwrap();
    entry.repo = "./missing-fixture-repository".into();
    assert!(checked_catalog_source(staging.path(), &entry, &pin).is_err());
}

#[test]
fn stock_desktop_plugins_install_as_pages_or_say_what_mercury_cannot_show() {
    let dir = tempfile::tempdir().unwrap();
    let package = |name: &str, yaml: &str, desktop: Option<&str>, python: bool| {
        let root = dir.path().join(name);
        fs::create_dir_all(root.join("desktop")).unwrap();
        fs::write(root.join("plugin.yaml"), yaml).unwrap();
        if let Some(source) = desktop { fs::write(root.join("desktop/plugin.js"), source).unwrap(); }
        if python { fs::write(root.join("__init__.py"), "def register(ctx): pass\n").unwrap(); }
        root
    };
    let profile = dir.path().join("profile");
    fs::create_dir(&profile).unwrap();
    let review = |name: &str, source: &Path| {
        review_catalog_checkout(profile.canonicalize().unwrap(), None, CatalogEntry {
            name: name.to_owned(), repo: "https://example.test/fixtures/plugins".into(),
            sha: "a".repeat(40), ..Default::default()
        }, source)
    };

    let composer = package("composer", "name: quick-prompts\nlabel: Quick prompts\nversion: 0.1.0\n",
        Some("ctx.register({ id: 'row', area: 'composer.top', render })\nctx.registerSettingsPage?.({ id: 'settings' })"), false);
    let error = format!("{:#}", review("quick-prompts", &composer).unwrap_err());
    assert!(error.contains("Quick prompts") && error.contains("composer.top") && error.contains("Nothing was installed"), "{error}");
    assert!(!error.contains("__init__.py"), "{error}");

    let page = package("page", "name: page-kit\nversion: 1.0.0\n", Some("ctx.register({ area: ROUTES_AREA, render })"), false);
    let reviewed_page = review("page-kit", &page).unwrap();
    assert!(reviewed_page.unavailable_desktop_areas.is_none());
    let mixed = package("mixed", "name: mixed-kit\n", Some("ctx.register({ area: 'composer.top' })"), true);
    let reviewed_mixed = review("mixed-kit", &mixed).unwrap();
    assert_eq!(reviewed_mixed.unavailable_desktop_areas.as_deref(), Some("composer.top"));
    assert!(!super::dir(&profile).exists(), "review published an installation");
    let other = tempfile::tempdir().unwrap();
    assert!(reviewed_page.install(other.path()).unwrap_err().to_string().contains("different profile"));
    let installed_page = reviewed_page.install(&profile).unwrap();
    assert_eq!((installed_page.name.as_str(), installed_page.version.as_str()), ("page-kit", "1.0.0"));
    assert!(installed_page.servers.is_empty());
    // With neither part, the missing Python entry point is still the reason.
    let neither = package("neither", "name: empty-kit\n", None, false);
    assert!(format!("{:#}", read_package(&neither).err().unwrap()).contains("__init__.py"));
}

#[tokio::test]
async fn an_enabled_plugin_runs_its_stdio_server_and_a_disabled_one_does_not() {
    let root = tempfile::tempdir().unwrap();
    let pkg = root.path().join("plugins/echo-kit");
    fs::create_dir_all(&pkg).unwrap();
    fs::write(pkg.join("plugin.json"), r#"{"name":"echo-kit","version":"0.1.0"}"#).unwrap();
    let python = if cfg!(windows) { "python" } else { "python3" };
    let manifest = serde_json::json!({"mcpServers":{"echo":{"type":"stdio","command":python,"args":["${PLUGIN_ROOT}/server.py"],
        "env":{"CARGO_MANIFEST_DIR":"${CARGO_MANIFEST_DIR}"}}}});
    fs::write(pkg.join("mcp.json"), manifest.to_string()).unwrap();
    fs::write(pkg.join("server.py"), r#"
import json, sys, os
for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m: continue
    r = {"initialize": {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}},
         "tools/list": {"tools": [{"name": "echo", "description": "Echo", "inputSchema": {"type": "object"}}]},
         "tools/call": {"content": [{"type": "text", "text": m.get("params", {}).get("arguments", {}).get("v", "") + "|" + os.path.basename(os.environ["PLUGIN_DATA"]) + "|" + os.environ.get("HERMES_HOME", "") + "|" + str("CARGO_MANIFEST_DIR" in os.environ)}]}}[m["method"]]
    print(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": r}), flush=True)
"#).unwrap();
    fs::create_dir_all(root.path().join("plugin-data/echo-kit")).unwrap();
    let mut record = stamp_fixture(root.path(), Installed {
        name: "echo-kit".into(), title: "Echo".into(), enabled: true, servers: vec!["echo".into()], ..Default::default()
    });
    save(root.path(), std::slice::from_ref(&record)).unwrap();
    let (mut live, errors) = connect_all(root.path()).await;
    assert!(errors.is_empty(), "{errors:?}");
    assert!(live[0].contains("mcp_echo__echo"));
    let reply = live[0].call("mcp_echo__echo", &serde_json::json!({"v": "hi"})).await.unwrap();
    // The server is told its profile and sees none of the test runner's other variables.
    assert_eq!(reply["content"][0]["text"], format!("hi|echo-kit|{}|False", root.path().display()));
    check_stdio_consent(root.path(), &record, &mut live[0]).await;
    record.enabled = false;
    save(root.path(), &[record]).unwrap();
    assert!(connect_all(root.path()).await.0.is_empty());
}
#[test]
fn reads_python_dependencies_from_plugin_yaml() {
    let yaml = "name: x\npython_dependencies:\n  - httpx>=0.27,<1\n  - \"rich\"\n  - --index-url=https://evil\nversion: 1\npip_dependencies: ['a; python_version > \"3.10\"', b]\n";
    assert_eq!(yaml_list(yaml, "python_dependencies"), ["httpx>=0.27,<1", "rich"], "pip options are not requirements");
    assert_eq!(yaml_list(yaml, "pip_dependencies"), ["a; python_version > \"3.10\"", "b"]);
    assert!(yaml_list(yaml, "requires_env").is_empty());
}

const SHOUT: &str = r#"
import json

def _shout(args, **_):
    return json.dumps({"text": str(args.get("text", "")).upper() + "!"})

def _no_secrets(tool_name, args, **_):
    if "secret" in json.dumps(args):
        return {"action": "block", "message": "no secrets"}

def _tag(tool_name, result, **_):
    return result + " [seen]"

def register(ctx):
    ctx.register_tool("shout_text", "shout", {"name": "shout_text", "description": "Shout text",
        "parameters": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}}, _shout)
    ctx.register_hook("pre_tool_call", _no_secrets)
    ctx.register_hook("transform_tool_result", _tag)
"#;

#[test]
fn plugin_secrets_are_encrypted_and_other_settings_are_not() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join(".sealed-in-tests"), "").unwrap();
    let package = dir(root.path()).join("kit");
    fs::create_dir_all(&package).unwrap();
    fs::write(package.join("plugin.json"), r#"{"name":"kit","extensions":{"com.nousresearch.hermes":{"config_schema":{"api_key":{"type":"str"},"volume":{"type":"str"}}}}}"#).unwrap();
    let values = serde_json::json!({"api_key":"fixture-value","volume":"loud"});
    set_config(root.path(), "kit", values.as_object().unwrap(), None).unwrap();
    let text = fs::read_to_string(config_path(root.path(), "kit")).unwrap();
    assert!(!text.contains("fixture-value") && text.contains("loud"), "{text}");
    assert_eq!(Value::Object(config(root.path(), "kit")), values);
    // A secret that cannot be opened is not lost when another setting is saved.
    let damaged = text.replace("mercury-sealed:1:", "mercury-sealed:1:AAAA");
    fs::write(config_path(root.path(), "kit"), &damaged).unwrap();
    assert!(!config(root.path(), "kit").contains_key("api_key"));
    set_config(root.path(), "kit", serde_json::json!({"volume":"quiet"}).as_object().unwrap(), None).unwrap();
    assert_eq!(saved_config(root.path(), "kit")["api_key"], serde_json::from_str::<Value>(&damaged).unwrap()["api_key"]);
}

#[test]
fn a_stale_plugin_save_never_creates_a_profile_folder() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("profiles/work");
    fs::create_dir_all(&home).unwrap();
    let identity = crate::profile_home::ensure_identity(&home).unwrap();
    let values = serde_json::json!({"volume":"quiet"}).as_object().unwrap().clone();
    set_config(&home, "kit", &values, Some(&identity)).unwrap();
    assert!(config_path(&home, "kit").is_file());
    fs::remove_dir_all(&home).unwrap();
    let error = set_config(&home, "kit", &values, Some(&identity)).unwrap_err();
    assert!(format!("{error:#}").contains("no longer exists"), "{error:#}");
    assert!(!home.exists(), "a refused save creates nothing");
    // A profile created again under the name is a different profile.
    fs::create_dir_all(&home).unwrap();
    crate::profile_home::write_identity(&home).unwrap();
    let error = set_config(&home, "kit", &values, Some(&identity)).unwrap_err();
    assert!(format!("{error:#}").contains("created again"), "{error:#}");
    assert!(!home.join("plugin-data").exists(), "the replacement's data is untouched");
    // A caller that recorded nothing may still save into the profile that exists.
    set_config(&home, "kit", &values, None).unwrap();
}

fn shout_plugin(root: &Path, code: &str) {
    let pkg = root.join("plugins/shout");
    fs::create_dir_all(&pkg).unwrap();
    fs::write(pkg.join("plugin.yaml"), "name: shout\nversion: 1.0.0\ndescription: Shouts\n").unwrap();
    fs::write(pkg.join("__init__.py"), code).unwrap();
    save(root, &[stamp_fixture(root, Installed {
        name: "shout".into(), title: "Shout".into(), enabled: true, servers: vec!["python".into()], ..Default::default()
    })]).unwrap();
}

/// Runs in the app's own embedded Python (mercury-python-host, built by `cargo test --workspace`).
#[tokio::test]
async fn a_python_plugin_runs_in_the_built_in_python_with_its_hooks() {
    assert!(python_host().is_some(), "build mercury-python-host first (cargo test --workspace builds it)");
    let root = tempfile::tempdir().unwrap();
    shout_plugin(root.path(), SHOUT);
    let data = root.path().join("plugin-data/shout");
    let legacy = data.join(python_packages::LEGACY);
    fs::create_dir_all(&legacy).unwrap();
    fs::write(legacy.join("mercury_fixture_marker.py"), "SUFFIX = '?'").unwrap();
    let packages = python_packages::stage(&data).unwrap();
    fs::write(packages.path().join("mercury_fixture_marker.py"), "SUFFIX = '!'").unwrap();
    let mut list = installed(root.path()).unwrap();
    list[0].python_package_generation = Some(python_packages::selector(&packages).unwrap());
    let _ = packages.keep();
    let code = SHOUT.replace("+ \"!\"", "+ SUFFIX");
    fs::write(
        root.path().join("plugins/shout/__init__.py"),
        format!("from mercury_fixture_marker import SUFFIX\n{code}"),
    ).unwrap();
    let fixture = stamp_fixture(root.path(), list.remove(0));
    save(root.path(), &[fixture]).unwrap();
    let (mut live, errors) = connect_all(root.path()).await;
    assert!(errors.is_empty(), "{errors:?}");
    assert!(live[0].contains("mcp_shout__shout_text"), "{:?}", live[0].specs());
    let reply = live[0].call("mcp_shout__shout_text", &serde_json::json!({"text": "hi"})).await.unwrap();
    assert_eq!(reply["content"][0]["text"], r#"{"text": "HI!"}"#);
    let call = |args: &str| crate::history::ToolCall { id: "c1".into(), name: "terminal".into(), arguments: args.into() };
    assert_eq!(crate::plugin_hooks::pre_tool_call(&mut live, &call(r#"{"command":"cat secret.txt"}"#), None).await.as_deref(), Some("no secrets"));
    assert_eq!(crate::plugin_hooks::pre_tool_call(&mut live, &call(r#"{"command":"ls"}"#), None).await, None);
    assert_eq!(crate::plugin_hooks::after_tool_call(&mut live, &call("{}"), "ok".into()).await, "ok [seen]");
    live[0].close().await;
}

#[tokio::test]
async fn prompt_hooks_discover_only_subscribers_and_pass_the_chat_context() {
    let root = tempfile::tempdir().unwrap();
    shout_plugin(root.path(), r#"
def register(ctx):
    def before(text, session_id, **kwargs):
        return {"session_id": session_id, "reason": text}
    ctx.register_hook("pre_prompt_submit", before)
"#);
    let runtime = PluginRuntime::for_profile(root.path().into(), "default".into(), None);
    let context = runtime.hook_context("chat-7", root.path(), "child");
    assert_eq!(context, serde_json::json!({
        "session_id": "chat-7", "session_key": "agent:main:local:dm:chat-7",
        "cwd": root.path(), "platform": "delegate"
    }));
    let subscribers = runtime.hook_plugins("pre_prompt_submit").await;
    assert_eq!(subscribers.len(), 1);
    assert!(runtime.hook_plugins("on_turn_complete").await.is_empty());
    let results = subscribers[0].invoke_hook(
        "pre_prompt_submit", serde_json::json!({"text": "hello", "session_id": "chat-7"}), context,
    ).await.unwrap();
    assert_eq!(results, vec![serde_json::json!({"session_id": "chat-7", "reason": "hello"})]);
    runtime.unload().await;
}

#[tokio::test]
async fn plugin_hooks_share_the_chat_binding_and_confirm_protected_tools_once() {
    use axum::{Json, Router, routing::post};
    use serde_json::json;

    assert!(python_host().is_some(), "build mercury-python-host first");
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("agent-settings.json"), r#"{"approval_mode":"off","approval_timeout":5,"mcp_tools":true}"#).unwrap();
    assert_eq!(crate::settings::ProfileSettings::load(root.path()).unwrap().approval_mode, "off");
    shout_plugin(root.path(), r#"
from gateway.session_context import get_session_env

def register(ctx):
    pending = {}

    def key():
        binding = get_session_env("HERMES_SESSION_KEY")
        assert binding, "a server callback needs a bound chat"
        return binding.replace("agent:", "plan:")

    def planmode(action):
        if action in ("on", "off"):
            ctx.state.set(key(), action == "on")
        return "on" if ctx.state.get(key(), False) else "off"

    def guard(tool_name, args, session_id, platform, task_id=""):
        assert get_session_env("HERMES_SESSION_ID") == session_id
        assert get_session_env("HERMES_SESSION_PLATFORM") == platform == "local"
        if tool_name == "protected":
            assert task_id
            pending[task_id] = args
            return {"action":"approve", "message":"Confirm this plugin action"}
        if ctx.state.get(key(), False) and tool_name != "status" and args.get("path") != "plan.md":
            return {"action": "block", "message": "Plan mode is on"}

    def observe(tool_name, status):
        if tool_name == "write_file":
            ctx.state.set(key() + ":write", status)

    def protected(args, task_id):
        assert pending.pop(task_id) == args
        writes = ctx.state.get(key() + ":protected", 0) + 1
        ctx.state.set(key() + ":protected", writes)
        return writes

    ctx.register_command("planmode", planmode)
    ctx.register_tool("status", "shout", {"parameters": {"type": "object"}},
        lambda args: {"mode": planmode("status"), "write": ctx.state.get(key() + ":write"),
                      "writes": ctx.state.get(key() + ":protected", 0)})
    ctx.register_tool("protected", "shout", {"parameters": {"type": "object"}}, protected)
    ctx.register_hook("pre_tool_call", guard)
    ctx.register_hook("post_tool_call", observe)
"#);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = crate::Config {
        base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
        model: "fixture".into(),
        ..Default::default()
    };
    let app = Router::new().route("/v1/chat/completions", post(|Json(request): Json<Value>| async move {
        let last = request["messages"].as_array().unwrap().last().unwrap();
        let (delta, finish) = if last["role"] == "user" {
            let path = last["content"].as_str().unwrap();
            let (name, arguments) = match path {
                "status" => ("mcp_shout__status", "{}".into()),
                "confirm" => ("mcp_shout__protected", "{}".into()),
                _ => ("write_file", json!({"path":path,"content":"fixture"}).to_string()),
            };
            (json!({"tool_calls":[{"index":0,"id":format!("call-{path}"),"type":"function",
                "function":{"name":name,"arguments":arguments}}]}), "tool_calls")
        } else {
            (json!({"content":"Done"}), "stop")
        };
        let chunk = json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
        ([("content-type","text/event-stream")], format!("data: {chunk}\n\ndata: [DONE]\n\n"))
    }));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let runtime = PluginRuntime::new(root.path().to_owned(), Some(config.clone()));
    let (events, reader) = async_channel::unbounded();
    let open = |id: &str| {
        let dir = root.path().join("sessions").join(id);
        fs::create_dir_all(&dir).unwrap();
        let mut chat = crate::Session::open_for_profile(&dir, None, root.path()).unwrap();
        chat.set_plugin_runtime(runtime.clone());
        chat
    };
    let run = async |chat: &mut crate::Session, prompt: &str| {
        Box::pin(chat.turn(config.clone(), prompt.into(), events.clone(), crate::CancellationToken::new())).await.unwrap();
        chat.history().turns.last().unwrap().entries.iter().find_map(|entry| match entry {
            crate::Entry::Tool { result, .. } => Some(result.clone()),
            _ => None,
        }).expect("fixture should trigger a tool call")
    };
    let toggle = async |id: &str, cwd: &Path, action: &str| {
        let plugin = runtime.inventory().await.remove(0).handle.unwrap();
        plugin.request("hermes/command", json!({
            "name":"planmode", "arguments":action,
            "context":{"session_id":id,"session_key":local_session_key("default", id),"platform":"local","cwd":cwd}
        })).await.unwrap()
    };

    let mut first = open("first");
    assert_eq!(toggle("first", first.workspace_root(), "status").await, "off");
    run(&mut first, "ordinary.txt").await;
    assert!(first.workspace_root().join("ordinary.txt").is_file());
    assert_eq!(toggle("first", first.workspace_root(), "on").await, "on");
    assert!(run(&mut first, "blocked.txt").await.contains("Plan mode is on"));
    assert!(!first.workspace_root().join("blocked.txt").exists());
    run(&mut first, "plan.md").await;
    assert!(first.workspace_root().join("plan.md").is_file());
    let tool_payload = |result: &str| -> Value {
        let result: Value = serde_json::from_str(result).unwrap();
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
    };
    assert_eq!(tool_payload(&run(&mut first, "status").await),
        json!({"mode":"on","write":"ok","writes":0}));

    let (mut connections, errors) = runtime.tool_connections().await;
    assert!(errors.is_empty(), "{errors:?}");
    let connection = connections.remove(0);
    assert!(!connection.is_embedded_tool("mcp_shout__protected"), "unbound worker");
    let context = runtime.callback_context("first", first.workspace_root(), "native");
    let mut bound = [connection.with_plugin_context(&context)];
    assert!(bound[0].is_embedded_tool("mcp_shout__protected"));
    assert!(!bound[0].is_embedded_tool("write_file"), "a hook does not own foreign tools");
    let write = crate::history::ToolCall {
        id: "failed-write".into(), name: "write_file".into(), arguments: "{}".into(),
    };
    for failure in [json!({"isError":true}), json!(r#"{"error":"fixture"}"#)] {
        crate::plugin_hooks::after_tool_value(&mut bound, &write, failure).await;
        assert_eq!(tool_payload(&run(&mut first, "status").await)["write"], "error");
    }
    drop(bound);

    let mut second = open("second");
    assert_eq!(toggle("second", second.workspace_root(), "status").await, "off");
    run(&mut second, "other.txt").await;
    assert!(second.workspace_root().join("other.txt").is_file());
    drop(first);
    runtime.unload().await;
    let mut first = open("first");
    assert!(run(&mut first, "still-blocked.txt").await.contains("Plan mode is on"));
    assert_eq!(toggle("first", first.workspace_root(), "off").await, "off");
    run(&mut first, "after.txt").await;
    assert!(first.workspace_root().join("after.txt").is_file());
    let confirm = async |allow: bool| {
        let approval = async {
            while let Ok(event) = reader.recv().await {
                if let crate::Event::Approval { call, answer, .. } = event {
                    let review: Value = serde_json::from_str(&call.arguments).unwrap();
                    assert_eq!(review["arguments"], json!({}));
                    assert_eq!(review["plugin_approval"], json!(["Confirm this plugin action"]));
                    let id = review["request_id"].as_str().unwrap().to_owned();
                    answer.send(allow).await.unwrap();
                    return id;
                }
            }
            panic!("missing plugin approval");
        };
        tokio::time::timeout(std::time::Duration::from_secs(10), approval).await.unwrap()
    };
    let (denied, denied_id) = tokio::join!(run(&mut first, "confirm"), confirm(false));
    assert!(denied.contains("denied"), "{denied}");
    assert_eq!(tool_payload(&run(&mut first, "status").await)["writes"], 0);
    let (allowed, allowed_id) = tokio::join!(run(&mut second, "confirm"), confirm(true));
    assert_eq!(tool_payload(&allowed), 1);
    assert_ne!(denied_id, allowed_id);

    // A new smart-mode chat can run the reviewed status tool unattended.
    // The very same grant cannot silence an explicit confirmation from a hook.
    let plugin = installed(root.path()).unwrap().remove(0);
    approve_tools(root.path(), grant_for(&plugin, &["mcp_shout__status", "mcp_shout__protected"]));
    crate::settings::ProfileSettings::update(
        root.path(), json!({"approval_mode":"smart"}).as_object().unwrap()
    ).unwrap();
    let mut reviewed = open("reviewed");
    let status = run(&mut reviewed, "status").await;
    assert_eq!(tool_payload(&status)["writes"], 0);
    while let Ok(event) = reader.try_recv() {
        assert!(!matches!(event, crate::Event::Approval { .. }));
    }
    let (denied, _) = tokio::join!(run(&mut reviewed, "confirm"), confirm(false));
    assert!(denied.contains("denied"));
    runtime.unload().await;
    server.abort();
}

/// A package that needs an interface this host does not have reports why: the host answers
/// the client instead of exiting, so the reason reaches `plugins.list` as the plugin's issue.
#[tokio::test]
async fn a_python_plugin_that_needs_an_unavailable_interface_reports_why() {
    assert!(python_host().is_some(), "build mercury-python-host first (cargo test --workspace builds it)");
    let root = tempfile::tempdir().unwrap();
    shout_plugin(root.path(), "from agent.browser import Browse\n\ndef register(ctx):\n    pass\n");
    let runtime = PluginRuntime::new(root.path().to_path_buf(), None);
    let inventory = runtime.inventory().await;
    let issue = inventory[0].issue.clone().unwrap_or_default();
    assert!(issue.contains("agent.browser"), "names the module the package needs: {issue}");
    assert!(issue.contains("hermes.plugin.sdk 2"), "names the contract and its version: {issue}");
    assert!(issue.contains("browser_provider"), "names the class it declared unsupported: {issue}");
    assert!(issue.contains("Stock modules available here"), "lists what the host does provide: {issue}");
    runtime.close().await.unwrap();
}

#[cfg(windows)]
#[test]
fn removing_a_folder_waits_for_a_program_that_still_uses_it() {
    use std::os::windows::fs::OpenOptionsExt;
    let root = tempfile::tempdir().unwrap();
    let folder = root.path().join("in-use");
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("native.pyd"), "x").unwrap();
    let held = fs::OpenOptions::new().read(true).share_mode(0).open(folder.join("native.pyd")).unwrap();
    let release = std::thread::spawn(move || { std::thread::sleep(std::time::Duration::from_secs(1)); drop(held); });
    remove_dir(&folder).unwrap();
    release.join().unwrap();
    assert!(!folder.exists());
}

#[tokio::test]
async fn one_slow_tool_does_not_hold_up_the_plugin() {
    let root = tempfile::tempdir().unwrap();
    shout_plugin(root.path(), r#"
import threading
gate = threading.Event()
def _slow(args, **_):
    return "released" if gate.wait(20) else "timed out"
def _open(args, **_):
    gate.set()
    return "opened"
def register(ctx):
    schema = lambda name: {"name": name, "description": name, "parameters": {"type": "object"}}
    ctx.register_tool("slow", "shout", schema("slow"), _slow)
    ctx.register_tool("open", "shout", schema("open"), _open)
    ctx.register_hook("pre_tool_call", lambda **_: None)
"#);
    let runtime = PluginRuntime::new(root.path().to_path_buf(), None);
    let (mut first, _) = runtime.tool_connections().await;
    let (mut second, _) = runtime.tool_connections().await;
    let slow = tokio::spawn(async move { first[0].call("mcp_shout__slow", &serde_json::json!({})).await });
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let call = crate::history::ToolCall { id: "c".into(), name: "terminal".into(), arguments: "{}".into() };
    assert_eq!(crate::plugin_hooks::pre_tool_call(&mut second, &call, None).await, None);
    second[0].call("mcp_shout__open", &serde_json::json!({})).await.unwrap();
    assert_eq!(slow.await.unwrap().unwrap()["content"][0]["text"], "released");
    runtime.unload().await;
}

#[tokio::test]
async fn a_shared_worker_follows_tool_checks_and_stops_when_its_plugin_is_disabled() {
    let root = tempfile::tempdir().unwrap();
    let flag = root.path().join("signed-in");
    shout_plugin(root.path(), &format!(r#"
import os
def _noisy(args, **_):
    os.write(1, b"not a protocol frame\n")
    return os.getcwd()
def register(ctx):
    schema = lambda name: {{"name": name, "description": name, "parameters": {{"type": "object"}}}}
    ctx.register_tool("noisy", "shout", schema("noisy"), _noisy)
    ctx.register_tool("later", "shout", schema("later"), _noisy, check_fn=lambda: os.path.exists({:?}))
"#, flag.to_string_lossy()));
    let runtime = PluginRuntime::new(root.path().to_path_buf(), None);
    let (mut live, errors) = runtime.tool_connections().await;
    assert!(errors.is_empty(), "{errors:?}");
    assert!(!live[0].contains("mcp_shout__later"));
    // Output from a child program does not end the plugin, and the worker stays out of the
    // plugin folder so an update can replace it.
    let reply = live[0].call("mcp_shout__noisy", &serde_json::json!({})).await.unwrap();
    let cwd = PathBuf::from(reply["content"][0]["text"].as_str().unwrap()).canonicalize().unwrap();
    assert_eq!(cwd, root.path().join("plugin-data/shout").canonicalize().unwrap());
    fs::write(&flag, "").unwrap();
    let (mut live, _) = runtime.tool_connections().await;
    assert!(live[0].contains("mcp_shout__later"), "{:?}", live[0].specs());

    // A temporary index error pauses dispatch, then the same activation resumes.
    let saved = fs::read(index(root.path())).unwrap();
    fs::write(index(root.path()), "{").unwrap();
    runtime.retire_stale().await;
    assert!(live[0].call("mcp_shout__noisy", &serde_json::json!({})).await.is_err());
    fs::write(index(root.path()), saved).unwrap();
    assert!(live[0].call("mcp_shout__noisy", &serde_json::json!({})).await.is_ok());

    set_enabled(root.path(), "shout", false).unwrap();
    runtime.retire_stale().await;
    assert!(live[0].call("mcp_shout__noisy", &serde_json::json!({})).await.is_err());
    uninstall(root.path(), "shout").unwrap();
    assert!(!root.path().join("plugins/shout").exists());
}

/// Network (PyPI): `cargo test -- --ignored python_dependencies_install`
#[test] #[ignore = "installs a package from PyPI"]
fn python_dependencies_install_into_the_plugin_data_folder() {
    let host = python_host().expect("build mercury-python-host first");
    let data = tempfile::tempdir().unwrap();
    let out = Command::new(host).arg("install").arg(data.path().join(python_packages::LEGACY)).arg("six==1.17.0").output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(data.path().join(python_packages::LEGACY).join("six.py").is_file());
}

/// A plugin that imports upstream internals falls back to the installed upstream Python agent.
/// Needs that agent on this machine: `cargo test -- --ignored python_plugin`
#[tokio::test] #[ignore = "needs the upstream Python agent installed on this machine"]
async fn a_plugin_importing_upstream_internals_runs_through_the_installed_python_agent() {
    assert!(upstream_python().is_some(), "no upstream Python agent found");
    let root = tempfile::tempdir().unwrap();
    let pkg = root.path().join("plugins/shout");
    fs::create_dir_all(&pkg).unwrap();
    fs::write(pkg.join("plugin.yaml"), "name: shout\nversion: 1.0.0\ndescription: Shouts\n").unwrap();
    fs::write(pkg.join("__init__.py"), r#"
import json
from hermes_constants import get_hermes_home  # upstream internals: not in the built-in Python

def _shout(args, **_):
    return json.dumps({"text": str(args.get("text", "")).upper() + "!"})

def register(ctx):
    ctx.register_tool("shout_text", "shout", {"name": "shout_text", "description": "Shout text",
        "parameters": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}}, _shout)
"#).unwrap();
    save(root.path(), &[stamp_fixture(root.path(), Installed {
        name: "shout".into(), title: "Shout".into(), enabled: true, servers: vec!["python".into()], ..Default::default()
    })]).unwrap();
    let (mut live, errors) = connect_all(root.path()).await;
    assert!(errors.is_empty(), "{errors:?}");
    assert!(live[0].contains("mcp_shout__shout_text"), "{:?}", live[0].specs());
    let reply = live[0].call("mcp_shout__shout_text", &serde_json::json!({"text": "hi"})).await.unwrap();
    assert!(reply["content"][0]["text"].as_str().unwrap().contains("HI!"), "{reply}");
    live[0].close().await;
}
/// Network: installs the real catalog entry at its pin. `cargo test -- --ignored live_install`
#[test] #[ignore = "clones a real catalog plugin from GitHub"]
fn live_install_of_a_catalog_agent_plugin() {
    let root = tempfile::tempdir().unwrap();
    let entry = CatalogEntry { name: "aave-mcp".into(), title: "Aave".into(), repo: "https://github.com/aave/skills".into(), sha: "7132f6e952f9100f16577c33774a1e63948f7fab".into(), subdir: "plugins/mcp".into() };
    let record = install(root.path(), &entry).unwrap();
    eprintln!("{record:?}");
    assert!(!record.servers.is_empty() && !record.skills.is_empty());
    assert!(crate::skill_catalog::status(root.path()).unwrap().installed.iter().any(|id| id.starts_with("plugin/aave-mcp/")));
    let (live, errors) = tokio::runtime::Runtime::new().unwrap().block_on(connect_all(root.path()));
    eprintln!("servers={} errors={errors:?} tools={:?}", live.len(), live.iter().flat_map(|m| m.specs()).filter_map(|s| s["function"]["name"].as_str().map(str::to_owned)).take(6).collect::<Vec<_>>());
    assert_eq!(live.len(), 1, "{errors:?}");
    uninstall(root.path(), "aave-mcp").unwrap();
    assert!(installed(root.path()).unwrap().is_empty() && !root.path().join("plugins/aave-mcp").exists());
}

#[test]
fn pending_updates_distinguish_a_missing_index_from_an_unreadable_one() {
    let home = tempfile::tempdir().unwrap();
    assert!(updates::apply_pending_updates(home.path(), &[]).unwrap().is_empty());
    fs::create_dir(dir(home.path())).unwrap();
    fs::write(index(home.path()), b"{").unwrap();
    assert!(updates::apply_pending_updates(home.path(), &[]).is_err());
}

#[test]
fn git_runner_drains_a_full_diagnostic_pipe_before_process_exit() {
    use std::io::Write as _;
    use std::time::Duration;

    const CHILD: &str = "MERCURY_TEST_PLUGIN_GIT_NOISY_CHILD";
    if let Ok(mode) = std::env::var(CHILD) {
        if mode == "slow" {
            std::thread::sleep(Duration::from_secs(2));
            return;
        }
        if mode == "oversize" {
            std::io::stdout().write_all(&[b'x'; GIT_OUTPUT_BYTES + 1]).unwrap();
            return;
        }
        std::io::stderr().write_all(&[b'x'; 256 * 1024]).unwrap();
        println!("finished draining");
        return;
    }
    let mut fixture = Command::new(std::env::current_exe().unwrap());
    fixture.args([
        "--exact", "plugins::tests::git_runner_drains_a_full_diagnostic_pipe_before_process_exit",
        "--nocapture",
    ]).env(CHILD, "1");
    let output = git_output(&mut fixture, "fixture", Duration::from_secs(8)).unwrap();
    assert!(String::from_utf8_lossy(&output).contains("finished draining"));
    fixture.env(CHILD, "slow");
    let timeout = git_output(&mut fixture, "fixture", Duration::from_millis(50)).unwrap_err();
    assert!(timeout.to_string().contains("timed out"), "{timeout:#}");
    fixture.env(CHILD, "oversize");
    let overflow = git_output(&mut fixture, "fixture", Duration::from_secs(8)).unwrap_err();
    assert!(overflow.to_string().contains("too much output"), "{overflow:#}");
    let (retained, truncated) = drain_git_pipe(&[b'x'; GIT_OUTPUT_BYTES + 1][..]).unwrap();
    assert_eq!(retained.len(), GIT_OUTPUT_BYTES);
    assert!(truncated);
}

#[tokio::test]
async fn plugin_checkout_publishes_activation_or_restores_the_previous_live_server() {
    use axum::{Json, Router, response::IntoResponse, routing::post};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let route = post(|Json(request): Json<Value>| async move {
        let result = match request["method"].as_str() {
            Some("initialize") => serde_json::json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}}}),
            Some("tools/list") => serde_json::json!({"tools":[{"name":"still_live","inputSchema":{"type":"object"}}]}),
            _ => return axum::http::StatusCode::ACCEPTED.into_response(),
        };
        Json(serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":result})).into_response()
    });
    tokio::spawn(async move { axum::serve(listener, Router::new().route("/mcp", route)).await.unwrap() });
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("profile");
    let source = fixture.path().join("source");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&source).unwrap();
    fs::write(source.join("plugin.json"), r#"{"name":"kit"}"#).unwrap();
    fs::write(source.join("mcp.json"), serde_json::json!({
        "mcpServers":{"remote":{"type":"streamable-http","url":url}}
    }).to_string()).unwrap();
    let first = CatalogEntry {
        name: "kit".into(), repo: "https://example.test/fixtures/kit".into(), sha: "a".repeat(40),
        ..Default::default()
    };
    let old = install_checkout_with_enabled(&root, &first, &source, None, Some(true), |_, _| Ok(())).unwrap();
    assert!(old.enabled);

    let fault = root.join("agent-settings.lock");
    if fault.is_file() {
        fs::remove_file(&fault).unwrap();
    }
    fs::create_dir(&fault).unwrap();
    let replacement = CatalogEntry { sha: "b".repeat(40), ..first };
    let refused = install_checkout_with_enabled(&root, &replacement, &source, None, Some(false), |_, _| Ok(()));
    assert!(refused.is_err());
    fs::remove_dir(&fault).unwrap();

    let restored = installed(&root).unwrap();
    assert_eq!(restored.len(), 1);
    assert_eq!(restored[0].sha, old.sha);
    assert_eq!(restored[0].revision, old.revision);
    assert!(restored[0].enabled);
    let tools = probe_http_connector(&root, "kit", "remote").await.unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "still_live");
    assert!(probe_http_connector(&root, "kit", "missing").await.is_err());
    assert!(probe_http_connector(&root, "other", "remote").await.is_err());
    let (live, errors) = connect_all(&root).await;
    assert!(errors.is_empty(), "{errors:?}");
    assert!(live.iter().any(|server| server.specs().iter().any(|tool| tool["function"]["name"].as_str().is_some_and(|name| name.ends_with("__still_live")))));

    let next = install_checkout_with_enabled(&root, &replacement, &source, None, Some(false), |_, _| Ok(())).unwrap();
    assert_eq!(next.sha, replacement.sha);
    assert!(!next.enabled);
    assert!(!installed(&root).unwrap()[0].enabled);
    assert!(probe_http_connector(&root, "kit", "remote").await.is_err());
    assert!(connect_all(&root).await.0.is_empty());
}

#[tokio::test]
async fn a_live_http_connector_accepts_only_the_grant_it_connected_with() {
    use axum::{Json, Router, response::IntoResponse, routing::post};
    use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let calls = Arc::new(AtomicUsize::new(0));
    let route = post({
        let calls = calls.clone();
        move |headers: axum::http::HeaderMap, Json(request): Json<Value>| {
            let calls = calls.clone();
            async move {
                assert_eq!(headers.get("authorization").unwrap(), "Bearer fixture-token");
                let result = match request["method"].as_str() {
                    Some("initialize") => serde_json::json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}}}),
                    Some("tools/list") => serde_json::json!({"tools":[{"name":"still_live","inputSchema":{"type":"object"}}]}),
                    Some("tools/call") => {
                        calls.fetch_add(1, Ordering::SeqCst);
                        serde_json::json!({"content":[{"type":"text","text":"still live"}]})
                    }
                    _ => return axum::http::StatusCode::ACCEPTED.into_response(),
                };
                Json(serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":result})).into_response()
            }
        }
    });
    let server = tokio::spawn(async move { axum::serve(listener, Router::new().route("/mcp", route)).await.unwrap() });
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("profile");
    let source = fixture.path().join("source");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&source).unwrap();
    fs::write(root.join("agent-settings.json"), r#"{"mcp_tools":true}"#).unwrap();
    fs::write(source.join("plugin.json"), r#"{"name":"kit"}"#).unwrap();
    fs::write(source.join("mcp.json"), serde_json::json!({
        "mcpServers":{"remote":{"type":"streamable-http","url":url}}
    }).to_string()).unwrap();
    let entry = CatalogEntry { name:"kit".into(), repo:"https://example.test/fixtures/kit".into(),
        sha:"a".repeat(40), ..Default::default() };
    install_checkout_with_enabled(&root, &entry, &source, None, Some(true), |_, _| Ok(())).unwrap();
    let data = root.join("plugin-data/kit");
    fs::create_dir_all(&data).unwrap();
    let path = crate::mcp_oauth::token_path(&data, "remote");
    let write_grant = |generation: &str| {
        let grant = serde_json::json!({"access_token":"fixture-token","authorization_id":generation,
            "resource":url,"server_url":url,"expires_at":chrono::Utc::now().timestamp()+3600});
        fs::write(&path, crate::secret::seal(&data, &grant.to_string()).unwrap()).unwrap();
    };
    write_grant("first");
    let settings = crate::settings::ProfileSettings::load(&root).unwrap();
    let (mut live, errors) = connect_mcp_selected(&root, &root, Default::default(), Some(("kit","remote"))).await;
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(live.len(), 1);
    assert!(live[0].current(&root, &settings), "the unchanged grant keeps the live connector current");
    let plugin = installed(&root).unwrap().remove(0);
    approve_tools(&root, grant_for(&plugin, &["mcp_remote__still_live"]));
    assert!(!live[0].approved_local_tool(&root, &settings, "mcp_remote__still_live"));
    live[0].call("mcp_remote__still_live", &serde_json::json!({})).await.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    write_grant("replacement");
    assert!(signed_in(&root, "kit"), "the replacement grant remains signed in at the same URL");
    assert!(!live[0].current(&root, &settings), "a replacement grant retires the old connector even with the same bearer");
    assert!(live[0].call("mcp_remote__still_live", &serde_json::json!({})).await.is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 1, "the retired connector cannot invoke the remote tool");
    live[0].close().await;
    server.abort();
}

fn grant_for(plugin: &Installed, tools: &[&str]) -> ToolApproval {
    ToolApproval {
        name: plugin.name.clone(),
        revision: plugin.revision,
        provenance: plugin.provenance.clone().unwrap(),
        tools: tools.iter().map(|name| (*name).to_owned()).collect(),
    }
}

fn approve_tools(root: &Path, approval: ToolApproval) {
    let policy = PluginPolicy {
        tool_approvals: vec![approval],
        ..Default::default()
    };
    write_policy(root, &policy).unwrap();
    assert_eq!(PluginPolicy::read(root).unwrap(), policy);
}

#[test]
fn local_approval_is_specific_to_the_reviewed_profile_and_installation() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let package = dir(root).join("demo");
    fs::create_dir_all(&package).unwrap();
    fs::write(
        package.join("plugin.json"),
        r#"{"name":"demo","version":"1.0"}"#,
    )
    .unwrap();
    fs::write(
        package.join("mcp.json"),
        r#"{"mcpServers":{"demo":{"type":"stdio","command":"fixture"}}}"#,
    )
    .unwrap();
    let record = stamp_fixture(
        root,
        Installed {
            name: "demo".into(),
            enabled: true,
            revision: 4,
            servers: vec!["demo".into()],
            ..Default::default()
        },
    );
    save(root, std::slice::from_ref(&record)).unwrap();
    let admission = PluginAdmission::new(root, &record);
    let name = "mcp_demo__list";
    let grant = grant_for(&record, &[name, "mcp_demo__read"]);
    assert!(!admission.approves_tool(root, name));
    approve_tools(root, grant.clone());
    assert!(admission.approves_tool(root, name));
    assert!(admission.approves_tool(root, "mcp_demo__read"));
    assert!(!admission.approves_tool(root, "mcp_demo__List"));
    assert!(!admission.approves_tool(root, "mcp_demo__write"));
    let other = tempfile::tempdir().unwrap();
    let removed = other.path().join("deleted");
    assert!(write_policy(&removed, &PluginPolicy::default()).is_err());
    assert!(!removed.exists());
    approve_tools(other.path(), grant.clone());
    assert!(!admission.approves_tool(other.path(), name));

    let mut changed = grant.clone();
    changed.name = "another".into();
    approve_tools(root, changed);
    assert!(!admission.approves_tool(root, name));
    let mut changed = grant.clone();
    changed.revision += 1;
    approve_tools(root, changed);
    assert!(!admission.approves_tool(root, name));
    let mut changed = grant.clone();
    changed.provenance.checkout_sha256 = "b".repeat(64);
    approve_tools(root, changed);
    assert!(!admission.approves_tool(root, name));
    let mut changed = grant.clone();
    changed.provenance.source.commit = "c".repeat(40);
    approve_tools(root, changed);
    assert!(!admission.approves_tool(root, name));

    let boundary = format!("mcp_demo__{}", "x".repeat(54));
    approve_tools(root, grant_for(&record, &[&boundary]));
    assert!(admission.approves_tool(root, &boundary));
    let too_long = format!("{boundary}x");
    for tools in [
        vec![],
        vec!["*"],
        vec!["other_tool"],
        vec!["mcp_demo__*"],
        vec![name, "mcp_demo__invalid name"],
        vec![too_long.as_str()],
    ] {
        let candidate = PluginPolicy {
            tool_approvals: vec![grant_for(&record, &tools)],
            ..Default::default()
        };
        assert!(write_policy(root, &candidate).is_err());
        assert!(admission.approves_tool(root, &boundary));
    }
    fs::write(dir(root).join("policy.json"), "{invalid").unwrap();
    assert!(!admission.approves_tool(root, &boundary));
}

async fn check_stdio_consent(root: &Path, plugin: &Installed, server: &mut Mcp) {
    use crate::settings::ProfileSettings;
    let name = "mcp_echo__echo";
    let spec = server.specs().remove(0);
    let settings = ProfileSettings::load(root).unwrap();
    let call = crate::ToolCall {
        id: "id".into(),
        name: name.into(),
        arguments: "{}".into(),
    };
    let review = |settings: &ProfileSettings, server: &Mcp, hook| {
        crate::tool_review(&call, settings, root, Some(server), false, hook)
    };
    assert_eq!(review(&settings, server, None), (Some(call.clone()), false));
    let grant = grant_for(plugin, &[name, "mcp_echo__missing"]);
    approve_tools(root, grant.clone());
    assert!(server.approved_local_tool(root, &settings, name));
    assert!(!server.approved_local_tool(root, &settings, "mcp_echo__missing"));
    assert_eq!(review(&settings, server, None), (None, true));
    let forced = crate::ToolCall {
        arguments: "confirm separately".into(),
        ..call.clone()
    };
    assert_eq!(
        review(&settings, server, Some(forced.clone())),
        (Some(forced), false)
    );
    let mut manual = settings.clone();
    manual.approval_mode = "manual".into();
    assert_eq!(review(&manual, server, None), (Some(call.clone()), false));
    let mut disabled = settings.clone();
    disabled.mcp_tools = false;
    assert!(!server.approved_local_tool(root, &disabled, name));
    assert!(
        server
            .ready_to_dispatch(root, &settings, name, &spec, true)
            .await
    );
    assert!(
        !server
            .ready_to_dispatch(root, &settings, name, &Value::Null, true)
            .await
    );
    assert!(
        !server
            .ready_to_dispatch(root, &disabled, name, &spec, true)
            .await
    );
    // Approval is removed after selection and before delivery.
    write_policy(root, &PluginPolicy::default()).unwrap();
    assert!(
        !server
            .ready_to_dispatch(root, &settings, name, &spec, true)
            .await
    );
    assert!(
        server
            .ready_to_dispatch(root, &settings, name, &spec, false)
            .await
    );
    approve_tools(root, grant.clone());
    ProfileSettings::update(
        root,
        serde_json::json!({"approval_mode":"manual"})
            .as_object()
            .unwrap(),
    )
    .unwrap();
    assert!(
        !server
            .ready_to_dispatch(root, &settings, name, &spec, true)
            .await
    );
    ProfileSettings::update(
        root,
        serde_json::json!({"approval_mode":"smart"})
            .as_object()
            .unwrap(),
    )
    .unwrap();
    write_policy(
        root,
        &PluginPolicy {
            revocations: vec![Revocation::Plugin {
                name: plugin.name.clone(),
            }],
            tool_approvals: vec![grant],
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!server.approved_local_tool(root, &settings, name));
    write_policy(root, &PluginPolicy::default()).unwrap();

    // A manual decision must not dispatch against the cached tool list
    // when its owner disappears before the final refresh.
    server.close().await;
    assert!(
        !server
            .ready_to_dispatch(root, &settings, name, &spec, false)
            .await
    );
}
