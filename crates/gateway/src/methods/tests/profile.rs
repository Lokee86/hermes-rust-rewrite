use super::*;

mod notes;

#[tokio::test]
async fn profile_project_and_usage_responses_match_the_stored_state() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("profiles/work");
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(&profile, config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
    assert_eq!(shared.profile_name, "work");
    assert_eq!(call("profiles.describe",json!({})).await.unwrap()["name"],"work");
    assert_eq!(call("profiles.list",json!({})).await.unwrap()["profiles"][0]["name"],"default");
    call("profiles.create",json!({"name":"sibling"})).await.unwrap();
    assert!(dir.path().join("profiles/sibling").is_dir());
    assert!(!profile.join("profiles/sibling").exists());
    let folder = dir.path().join("example");
    fs::create_dir(&folder).unwrap();
    assert!(call("projects.create",json!({"primary_path":folder,"name":"x".repeat(201)})).await.is_err());
    assert!(shared.library.projects().unwrap().is_empty());
    let mut history = json!({"version":1,"summary":{"text":"prior","through":1,"compressions":3},"turns":[{"prompt":"old","model":"m","entries":[{"role":"assistant","text":"first tool","calls":[{"id":"a","name":"read_file","arguments":"{}"}]},{"role":"tool","id":"a","name":"read_file","result":"sample","approved":true},{"role":"assistant","text":"second round","calls":[]}],"status":{"state":"complete"}},{"prompt":"new","model":"m","entries":[{"role":"assistant","text":"answer","calls":[]}],"status":{"state":"complete"}}]});
    let stamp=chrono::Utc::now().timestamp_nanos_opt().unwrap();
    let rec = |i: usize, time: i64| json!({"id":format!("review-{i}"),"text":"msg","attachments":[],"model":"m","options":{},"sequence":i+1,"generation":i+1,"status":"terminal","outcome":"complete","turn_index":i,"admitted_ns":time});
    let mut auth=serde_json::to_value(Authority::default()).unwrap();
    auth["receipts"]=json!([rec(0,stamp-40*86400*1000000000),rec(1,stamp)]);
    history["authority"]=auth;
    let s = shared.library.create_session(None,Some("Active chat")).unwrap();
    mercury_engine::restore_conversation(&s.directory,history).unwrap();
    let metrics=call("insights.get",json!({"days":1})).await.unwrap();
    assert_eq!(metrics["messages"],2);
    let usage=call("session.usage",json!({"session_id":s.id})).await.unwrap();
    assert_eq!(usage["calls"],3);
    assert_eq!(usage["compressions"],3);
    assert_eq!((usage["prompt"].clone(),usage.get("cache_hit_pct")),(json!(0),None),"nothing reported yet");
    // Each line is one provider request; the totals cover every request in the chat.
    let line=|input:u64,read:u64,write:u64|json!({"at_ms":1,"turn":0,"model":"m","route":"r","input":input,"output":5,"cache_read":read,"cache_write":write}).to_string();
    let marked=json!({"at_ms":1,"turn":0,"model":"m","route":"r","cache_ttl":"1h","input":0,"output":0,"cache_read":0,"cache_write":0}).to_string();
    fs::write(s.directory.join("usage.jsonl"),format!("{marked}\n{}\n{}\n",line(100,0,20),line(10,70,0))).unwrap();
    let usage=call("session.usage",json!({"session_id":s.id})).await.unwrap();
    assert_eq!((usage["input"].clone(),usage["output"].clone(),usage["cache_read"].clone(),usage["cache_write"].clone()),(json!(110),json!(10),json!(70),json!(20)));
    assert_eq!((usage["prompt"].clone(),usage["total"].clone(),usage["cache_hit_pct"].clone()),(json!(200),json!(210),json!(35)));
    assert_eq!(usage["cache_ttl"],"1h","an unmarked request after it keeps the tier");
    assert_eq!(usage["calls"],3);
    gateway.shutdown().await.unwrap();
}

#[test]
fn verification_kind_matches_whole_tokens_not_substrings() {
    assert_eq!(verification_kind("git checkout -- ."), None);
    assert_eq!(verification_kind("echo latest build"), None);
    assert_eq!(verification_kind("echo build"), None);
    assert_eq!(verification_kind("echo pytest"), None);
    assert_eq!(verification_kind("printf check"), None);
    assert_eq!(verification_kind("git log --oneline"), None);
    assert_eq!(verification_kind("cargo test --lib"), Some("test"));
    assert_eq!(verification_kind("python3 -m unittest discover -q"), Some("test"));
    assert_eq!(verification_kind("cargo clippy --all-targets"), Some("lint"));
    assert_eq!(verification_kind("cargo check"), Some("check"));
    assert_eq!(verification_kind("cargo fmt --check"), Some("format"));
    assert_eq!(verification_kind("cargo test 2>&1"), Some("test"));
    assert_eq!(verification_kind("false && cargo test"), None);
    assert_eq!(verification_kind("cargo test | tee out.txt"), None);
    assert_eq!(verification_kind("cargo build; echo done"), None);
}

#[tokio::test]
async fn verification_status_reports_recorded_evidence_and_stale_edits() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("profiles/work");
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(&profile, config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    // A bare probe on a profile with no workspace is not applicable.
    let probe = call("verification.status", json!({})).await.unwrap();
    assert_eq!(probe, json!({"verification": {"status": "not_applicable", "evidence": null}}));

    let folder = dir.path().join("example");
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("Cargo.toml"), "[package]\nname = \"example\"\n").unwrap();
    let root = folder.canonicalize().unwrap();
    let unverified = call("verification.status", json!({"cwd": folder})).await.unwrap()["verification"].clone();
    assert_eq!(unverified["status"], "unverified");
    assert_eq!(unverified["evidence"], Value::Null);
    assert_eq!(unverified["root"], json!(root.display().to_string()));
    assert_eq!(unverified["session_id"], Value::Null);
    // Checkpoints are off by default, so edits are not checked, not empty.
    assert_eq!(unverified["changed_paths"], Value::Null);

    // A recorded terminal run in the transcript is the evidence.
    let now = chrono::Utc::now().timestamp_nanos_opt().unwrap();
    let history = json!({"version":1,"turns":[{
        "prompt":"run the suite","model":"m",
        "entries":[
            {"role":"assistant","text":"","calls":[{"id":"c1","name":"terminal","arguments":json!({"command":"python3 -m unittest discover -q"}).to_string()}],"continuation":null},
            {"role":"tool","id":"c1","name":"terminal","approved":true,"result":json!({"exit_code":0,"output":"OK","cwd":root.display().to_string()}).to_string()}
        ],
        "status":{"state":"complete"},
        "message_times":[now - 60_000_000_000, now - 10_000_000_000, now]
    }]});
    let session = shared.library.create_session(None, Some("Verification chat")).unwrap();
    mercury_engine::restore_conversation(&session.directory, history).unwrap();
    let passed = call("verification.status", json!({"session_id": session.id.clone(), "cwd": folder})).await.unwrap()["verification"].clone();
    assert_eq!(passed["status"], "passed");
    assert_eq!(passed["session_id"], json!(session.id));
    assert_eq!(passed["evidence"]["kind"], "test");
    assert_eq!(passed["evidence"]["scope"], "full");
    assert_eq!(passed["evidence"]["status"], "passed");
    assert_eq!(passed["evidence"]["exit_code"], 0);
    assert_eq!(passed["evidence"]["command"], "python3 -m unittest discover -q");
    assert_eq!(passed["evidence"]["output_summary"], "OK");
    assert_eq!(passed["evidence"]["root"], json!(root.display().to_string()));

    // A recorded edit after that run makes the evidence stale.
    let edits = json!({"checkpoints_enabled":true});
    ProfileSettings::update(&shared.library, edits.as_object().unwrap()).unwrap();
    let edited = folder.join("src.rs");
    let later = (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let index = json!({"records":[{
        "id":"checkpoint-1","created_at":later,"label":"edit","workspace":root,"path":edited,
        "before":null,"after_hash":null,"after_bytes":3,"mode":null,"root_identity":null,
        "ready":true,"restored_at":null
    }]});
    let checkpoints = profile.join("checkpoints");
    fs::create_dir_all(&checkpoints).unwrap();
    fs::write(checkpoints.join("native-files.json"), serde_json::to_vec(&index).unwrap()).unwrap();
    let stale = call("verification.status", json!({"session_id": session.id.clone(), "cwd": folder})).await.unwrap()["verification"].clone();
    assert_eq!(stale["status"], "stale");
    assert_eq!(stale["evidence"]["exit_code"], 0);
    assert_eq!(stale["changed_paths"], json!([edited.display().to_string()]));
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn usage_bars_returns_contract_shaped_bars_from_insights_data() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    // Empty profile: contract-shaped model, empty bars, no dollar fields.
    let empty = call("usage.bars", json!({})).await.unwrap();
    assert_eq!(empty["ok"], true);
    assert_eq!(empty["available"], true);
    assert_eq!(empty["status"], "free");
    assert_eq!(empty["has_topup"], false);
    assert!(empty["subscription_remaining_display"].is_null());
    assert!(empty["plan_name"].is_null());
    assert_eq!(empty["plan_bar"], json!({"kind":"plan","remaining_display":"0 sessions","total_display":"0 sessions","spent_display":"0 sessions","pct_used":null,"fill_fraction":0.0}));
    assert_eq!(empty["topup_bar"]["remaining_display"], "0 messages");

    // One recent session with one recent turn (prompt + one entry = 2 messages),
    // mirroring the insights.get fixture above.
    let stamp = chrono::Utc::now().timestamp_nanos_opt().unwrap();
    let mut history = json!({"version":1,"summary":{"text":"prior","through":1,"compressions":3},"turns":[{"prompt":"old","model":"m","entries":[{"role":"assistant","text":"first","calls":[]}],"status":{"state":"complete"}},{"prompt":"new","model":"m","entries":[{"role":"assistant","text":"answer","calls":[]}],"status":{"state":"complete"}}]});
    let rec = |i: usize, time: i64| json!({"id":format!("review-{i}"),"text":"msg","attachments":[],"model":"m","options":{},"sequence":i+1,"generation":i+1,"status":"terminal","outcome":"complete","turn_index":i,"admitted_ns":time});
    let mut auth = serde_json::to_value(Authority::default()).unwrap();
    auth["receipts"] = json!([rec(0, stamp - 40 * 86400 * 1000000000), rec(1, stamp)]);
    history["authority"] = auth;
    let s = shared.library.create_session(None, Some("Active chat")).unwrap();
    mercury_engine::restore_conversation(&s.directory, history).unwrap();

    let bars = call("usage.bars", json!({"days":1})).await.unwrap();
    assert_eq!(bars["available"], true);
    assert_eq!(bars["plan_bar"], json!({"kind":"plan","remaining_display":"1 session","total_display":"1 session","spent_display":"0 sessions","pct_used":0,"fill_fraction":1.0}));
    assert_eq!(bars["topup_bar"], json!({"kind":"topup","remaining_display":"2 messages","total_display":"2 messages","spent_display":"0 messages","pct_used":null,"fill_fraction":1.0}));

    // Params mirror insights.get: a non-string profile is invalid, while a
    // non-numeric days falls back to the default window like insights.get.
    assert!(call("usage.bars", json!({"profile":5})).await.is_err());
    let defaulted = call("usage.bars", json!({"days":"x","profile":shared.profile_name.clone()})).await.unwrap();
    assert_eq!(defaulted["plan_bar"]["total_display"], "1 session");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn profile_assets_roundtrip_clear_and_reject_bad_input() {
    use base64::Engine;
    let encode = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
    call("profiles.create", json!({"name":"work","soul":"Be brief."})).await.unwrap();
    let home = dir.path().join("profiles/work");

    // Absent is found:false, not an error.
    assert_eq!(call("profiles.get_asset", json!({"name":"work"})).await.unwrap(), json!({"found":false}));

    let mut png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    png.extend_from_slice(b"fixture-png");
    let png_url = format!("data:image/png;base64,{}", encode(&png));
    let stored = call("profiles.set_asset", json!({"name":"work","data":png_url.as_str()})).await.unwrap();
    assert_eq!(stored, json!({"ok":true,"asset":"avatar","size":png.len()}));
    assert_eq!(fs::read(home.join("assets/avatar.png")).unwrap(), png);
    let read = call("profiles.get_asset", json!({"name":"work"})).await.unwrap();
    assert_eq!(read, json!({"found":true,"mime":"image/png","size":png.len(),"data":png_url.as_str()}));
    // The contract's `profile` routing label may name this gateway itself.
    let routed = call("profiles.get_asset", json!({"profile":"default","name":"work"})).await.unwrap();
    assert_eq!(routed["found"], true);

    // Bare base64 is sniffed too, and one canonical file replaces the last format.
    let mut jpg = vec![0xff, 0xd8, 0xff];
    jpg.extend_from_slice(b"fixture-jpg");
    call("profiles.set_asset", json!({"name":"work","data":encode(&jpg)})).await.unwrap();
    assert_eq!(fs::read(home.join("assets/avatar.jpg")).unwrap(), jpg);
    assert!(!home.join("assets/avatar.png").exists());
    let read = call("profiles.get_asset", json!({"name":"work"})).await.unwrap();
    assert_eq!(read["mime"], "image/jpeg");
    assert_eq!(read["data"], format!("data:image/jpeg;base64,{}", encode(&jpg)));

    let mut webp = b"RIFF".to_vec();
    webp.extend_from_slice(&[0, 0, 0, 0]);
    webp.extend_from_slice(b"WEBPfixture-webp");
    let webp_url = format!("data:image/webp;base64,{}", encode(&webp));
    call("profiles.set_asset", json!({"name":"work","asset":"avatar","data":webp_url})).await.unwrap();
    assert_eq!(fs::read(home.join("assets/avatar.webp")).unwrap(), webp);
    assert!(!home.join("assets/avatar.jpg").exists());
    assert_eq!(call("profiles.get_asset", json!({"name":"work"})).await.unwrap()["mime"], "image/webp");

    // The write needs the private client, exactly as profiles.create does; the read does not.
    let other = peer(false);
    assert!(shared.dispatch("profiles.create", &json!({"name":"x"}), &other).await.is_err());
    assert!(shared.dispatch("profiles.set_asset", &json!({"name":"work","data":png_url.as_str()}), &other).await.is_err());
    assert_eq!(shared.dispatch("profiles.get_asset", &json!({"name":"work"}), &other).await.unwrap()["found"], true);
    assert_eq!(fs::read(home.join("assets/avatar.webp")).unwrap(), webp);

    let cleared = call("profiles.set_asset", json!({"name":"work","clear":true})).await.unwrap();
    assert_eq!(cleared, json!({"ok":true,"asset":"avatar","size":0,"removed":1}));
    assert_eq!(call("profiles.get_asset", json!({"name":"work"})).await.unwrap(), json!({"found":false}));
    call("profiles.set_asset", json!({"name":"work","data":png_url.as_str()})).await.unwrap();
    let cleared = call("profiles.set_asset", json!({"name":"work","clear":"yes"})).await.unwrap();
    assert_eq!(cleared["removed"], 1);

    for (method, params) in [
        ("profiles.set_asset", json!({"name":"work","asset":"banner","data":png_url.as_str()})),
        ("profiles.get_asset", json!({"name":"work","asset":"banner"})),
        ("profiles.set_asset", json!({"name":"work","asset":"../SOUL","data":png_url.as_str()})),
        ("profiles.get_asset", json!({"name":"work","asset":"../../SOUL"})),
        ("profiles.set_asset", json!({"name":"work","asset":"avatar/../SOUL","data":png_url.as_str()})),
        ("profiles.set_asset", json!({"name":"work","data":encode(b"not an image at all")})),
        ("profiles.set_asset", json!({"name":"work","data":"!!not-base64!!"})),
        ("profiles.set_asset", json!({"name":"work"})),
        ("profiles.set_asset", json!({"name":"work","clear":false})),
        ("profiles.get_asset", json!({})),
        ("profiles.set_asset", json!({"data":png_url.as_str()})),
        ("profiles.get_asset", json!({"name":"ghost"})),
        ("profiles.set_asset", json!({"name":"ghost","data":png_url.as_str()})),
    ] {
        assert!(call(method, params.clone()).await.is_err(), "{method} {params}");
    }
    let mut oversized = png.clone();
    oversized.resize(2_000_001, 0);
    assert!(call("profiles.set_asset", json!({"name":"work","data":encode(&oversized)})).await.is_err());
    // No rejected call touched the profile's own files.
    assert_eq!(fs::read_to_string(home.join("SOUL.md")).unwrap(), "Be brief.");
    assert!(!home.join("assets/avatar.png").exists());
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn profiles_configure_applies_sections_and_gates_writes() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
    call("profiles.create", json!({"name":"work","soul":"Be brief."})).await.unwrap();
    let home = dir.path().join("profiles/work");

    // No sections carried: upstream answers ok with an empty applied map.
    assert_eq!(call("profiles.configure", json!({"name":"work"})).await.unwrap(), json!({"ok":true,"applied":{}}));

    let saved = call("profiles.configure", json!({"name":"work","soul":"Be terse.","model":"other-model","provider":"nous",
        "disabled_skills":[],"enabled_toolsets":["file","terminal"],"enabled_mcp_servers":[]})).await.unwrap();
    assert_eq!(saved, json!({"ok":true,"applied":{"soul":true,"model":true,"skills":true,"toolsets":true,"mcp_servers":true}}));
    // The editor snapshot reads the save back: soul, model pin, skills and toolsets.
    let described = call("profiles.describe", json!({"name":"work"})).await.unwrap();
    assert_eq!(described["soul"], "Be terse.");
    assert_eq!(described["model"]["default"], "other-model");
    assert!(described["skills"].as_array().unwrap().iter().all(|skill| skill["enabled"] == true));
    let enabled: Vec<_> = described["toolsets"].as_array().unwrap().iter()
        .filter(|toolset| toolset["enabled"] == true).map(|toolset| toolset["name"].as_str().unwrap()).collect();
    assert_eq!(enabled, ["file", "terminal"]);
    assert_eq!(fs::read_to_string(home.join("SOUL.md")).unwrap(), "Be terse.");

    let flags = ProfileSettings::load(&home).unwrap();
    assert!(!flags.web_tools && !flags.media_tools);
    let saved = call("profiles.configure", json!({"name":"work","enabled_toolsets":["web","media"]})).await.unwrap();
    assert_eq!(saved["applied"]["toolsets"], true);
    let active = call("profiles.describe", json!({"name":"work"})).await.unwrap();
    let groups: Vec<_> = active["toolsets"].as_array().unwrap().iter().filter(|ts| ts["enabled"] == true)
        .map(|ts| ts["name"].as_str().unwrap()).collect();
    assert_eq!(groups, ["web", "media"]);

    // Sections are independent: an unknown toolset fails its section, not the save.
    let partial = call("profiles.configure", json!({"name":"work","soul":"Be short.","enabled_toolsets":["unknown_toolset"],
        "enabled_mcp_servers":["no_such_server"],"description":"hi","ui_meta":{"a":1}})).await.unwrap();
    assert_eq!(partial, json!({"ok":false,"applied":{"ui_meta":false,"soul":true,"description":false,"toolsets":false,"mcp_servers":false}}));
    assert_eq!(call("profiles.describe", json!({"name":"work"})).await.unwrap()["soul"], "Be short.");

    // Model without a provider pins nothing, as upstream.
    let unpinned = call("profiles.configure", json!({"name":"work","model":"sneaky"})).await.unwrap();
    assert_eq!(unpinned, json!({"ok":true,"applied":{}}));
    assert_eq!(call("profiles.describe", json!({"name":"work"})).await.unwrap()["model"]["default"], "other-model");

    for params in [json!({"soul":"x"}), json!({"name":"ghost","soul":"x"}), json!({"name":"../SOUL","soul":"x"})] {
        assert!(call("profiles.configure", params.clone()).await.is_err(), "{params}");
    }
    // The write needs the private client, exactly as profiles.create does.
    let other = peer(false);
    assert!(shared.dispatch("profiles.configure", &json!({"name":"work","soul":"x"}), &other).await.is_err());
    assert_eq!(fs::read_to_string(home.join("SOUL.md")).unwrap(), "Be short.");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn spawn_tree_snapshots_roundtrip_list_load_and_reject_bad_input() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
    let root = fs::canonicalize(dir.path()).unwrap().join("spawn-trees");

    // Nothing saved yet is an empty list for the default and a named session alike.
    assert_eq!(call("spawn_tree.list", json!({})).await.unwrap(), json!({"entries": []}));
    assert_eq!(
        call("spawn_tree.list", json!({"session_id": "sess-x"})).await.unwrap(),
        json!({"entries": []})
    );

    let subagents = json!([{"id": "a", "goal": "one"}, {"id": "b", "goal": "two", "extra": {"x": 1}}]);
    let saved = call("spawn_tree.save", json!({
        "session_id": "sess-x",
        "started_at": 1700000000.5,
        "finished_at": 1700000100.25,
        "label": "evening run",
        "subagents": subagents,
    })).await.unwrap();
    let first_path = saved["path"].as_str().unwrap().to_owned();
    assert_eq!(saved["session_id"], "sess-x");
    assert!(first_path.contains("20231114T221500-250-") && first_path.ends_with(".json"), "{first_path}");
    let snapshot = json!({
        "session_id": "sess-x",
        "started_at": 1700000000.5,
        "finished_at": 1700000100.25,
        "label": "evening run",
        "subagents": subagents,
    });
    assert_eq!(
        serde_json::from_str::<Value>(&fs::read_to_string(&first_path).unwrap()).unwrap(),
        snapshot.clone()
    );

    let later = call("spawn_tree.save", json!({
        "session_id": "sess-x",
        "finished_at": 1700000200.0,
        "label": "later run",
        "subagents": [{"id": "c"}],
    })).await.unwrap();
    let listed = call("spawn_tree.list", json!({"session_id": "sess-x"})).await.unwrap();
    let entries = listed["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["path"], later["path"]);
    assert_eq!(entries[0]["label"], "later run");
    assert_eq!(entries[0]["count"], 1);
    assert_eq!(entries[1]["path"], first_path.as_str());
    assert_eq!(entries[1]["label"], "evening run");
    assert_eq!(entries[1]["count"], 2);
    assert_eq!(entries[1]["started_at"], 1700000000.5);

    // Load returns the snapshot file exactly as saved; a newer save in another
    // session is visible cross-session, newest first, and limit truncates.
    assert_eq!(call("spawn_tree.load", json!({"path": first_path.clone()})).await.unwrap(), snapshot.clone());
    call("spawn_tree.save", json!({
        "session_id": "sess-other",
        "finished_at": 1700000300.0,
        "label": "other run",
        "subagents": [{"id": "d"}],
    })).await.unwrap();
    let cross = call("spawn_tree.list", json!({"cross_session": true})).await.unwrap();
    assert_eq!(cross["entries"].as_array().unwrap().len(), 3);
    assert_eq!(cross["entries"][0]["label"], "other run");
    let limited = call("spawn_tree.list", json!({"session_id": "sess-x", "limit": 1})).await.unwrap();
    assert_eq!(limited["entries"].as_array().unwrap().len(), 1);
    assert_eq!(limited["entries"][0]["label"], "later run");
    // A zero limit means the upstream default of 50, not an empty page.
    let zero = call("spawn_tree.list", json!({"session_id": "sess-x", "limit": 0})).await.unwrap();
    assert_eq!(zero["entries"].as_array().unwrap().len(), 2);

    // No session id saves under `default` and reports the empty id upstream
    // returns; a started_at of zero is no start time, as upstream treats it.
    let defaulted = call("spawn_tree.save", json!({
        "started_at": 0,
        "finished_at": 1700000400.0,
        "subagents": [{"id": "e"}],
    })).await.unwrap();
    assert_eq!(defaulted["session_id"], "");
    let default_path = Path::new(defaulted["path"].as_str().unwrap());
    assert_eq!(default_path.parent().unwrap(), root.join("default").as_path());
    let loaded_default = call("spawn_tree.load", json!({"path": defaulted["path"]})).await.unwrap();
    assert_eq!(loaded_default["started_at"], json!(null));
    assert_eq!(loaded_default["label"], "");

    // A finished_at of zero means now, again as upstream treats it.
    let now_saved = call("spawn_tree.save", json!({
        "session_id": "sess-now",
        "finished_at": 0,
        "subagents": [{"id": "f"}],
    })).await.unwrap();
    let loaded_now = call("spawn_tree.load", json!({"path": now_saved["path"]})).await.unwrap();
    assert!(loaded_now["finished_at"].as_f64().unwrap() > 1_700_000_000.0);

    // A session id cannot traverse out of the root: separators sanitize away.
    let escaped = call("spawn_tree.save", json!({
        "session_id": "../../evil",
        "finished_at": 1700000500.0,
        "subagents": [{"id": "g"}],
    })).await.unwrap();
    let escaped_path = Path::new(escaped["path"].as_str().unwrap());
    assert_eq!(escaped_path.parent().unwrap().parent().unwrap(), root.as_path());

    // The write needs the private client, exactly as profiles.set_asset does;
    // the reads do not.
    let other = peer(false);
    assert!(shared.dispatch("spawn_tree.save", &json!({"subagents": [{"id": "h"}]}), &other).await.is_err());
    assert!(shared.dispatch("spawn_tree.list", &json!({"session_id": "sess-x"}), &other).await.is_ok());
    assert_eq!(
        shared.dispatch("spawn_tree.load", &json!({"path": first_path.clone()}), &other).await.unwrap(),
        snapshot.clone()
    );

    // The contract's `profile` routing label may name this gateway itself,
    // and no other profile.
    assert!(call("spawn_tree.list", json!({"profile": shared.profile_name.clone()})).await.is_ok());
    assert!(call("spawn_tree.list", json!({"profile": "someone-else"})).await.is_err());

    // Index rows whose snapshot was deleted drop out of the list.
    fs::remove_file(&first_path).unwrap();
    let after_delete = call("spawn_tree.list", json!({"session_id": "sess-x"})).await.unwrap();
    assert_eq!(after_delete["entries"].as_array().unwrap().len(), 1);
    assert!(call("spawn_tree.load", json!({"path": first_path.clone()})).await.is_err());

    // Unknown trees error instead of inventing empty snapshots, and a path
    // outside the root is refused whether it exists or not.
    let outside_file = dir.path().join("outside.json");
    fs::write(&outside_file, "{}").unwrap();
    for params in [
        json!({"path": root.join("sess-x/nope.json")}),
        json!({"path": outside_file.clone()}),
        json!({"path": root.join("sess-missing/nope.json")}),
        json!({"path": "../../outside.json"}),
        json!({"path": root.join("sess-x/../../outside.json")}),
    ] {
        assert!(call("spawn_tree.load", params.clone()).await.is_err(), "{params}");
    }
    let outside_error = call("spawn_tree.load", json!({"path": outside_file.clone()})).await.unwrap_err();
    assert_eq!(outside_error.code, 4030, "{}", outside_error.message);
    #[cfg(unix)]
    {
        let link = root.join("sess-x/link.json");
        std::os::unix::fs::symlink(&outside_file, &link).unwrap();
        assert!(call("spawn_tree.load", json!({"path": link})).await.is_err());
    }

    // A non-object snapshot cannot satisfy the load contract, and a legacy
    // directory without an index still lists, degrading the bad file to a
    // fallback row, as upstream's records tests require.
    let legacy = root.join("sess-y");
    fs::create_dir_all(&legacy).unwrap();
    fs::write(legacy.join("bad.json"), "\"not a snapshot\"").unwrap();
    fs::write(
        legacy.join("good.json"),
        serde_json::to_string(&json!({"session_id": "sess-y", "label": "ok", "subagents": [{}]})).unwrap(),
    ).unwrap();
    let bad_path = legacy.join("bad.json");
    let bad_error = call("spawn_tree.load", json!({"path": bad_path})).await.unwrap_err();
    assert!(bad_error.message.contains("not a JSON object"), "{}", bad_error.message);
    let legacy_listed = call("spawn_tree.list", json!({"session_id": "sess-y"})).await.unwrap();
    let legacy_entries = legacy_listed["entries"].as_array().unwrap();
    assert_eq!(legacy_entries.len(), 2);
    assert!(legacy_entries.iter().any(|entry| entry["label"] == "ok"));
    assert!(legacy_entries.iter().any(|entry| entry["label"] == "" && entry["count"] == 0));

    // Invalid saves and loads are rejected and touch nothing.
    for params in [
        json!({}),
        json!({"subagents": []}),
        json!({"subagents": {}}),
        json!({"subagents": null}),
        json!({"session_id": 5, "subagents": [{"id": "a"}]}),
        json!({"session_id": "sess-x", "subagents": [{"id": "a"}], "started_at": "abc"}),
        json!({"session_id": "sess-x", "subagents": [{"id": "a"}], "finished_at": true}),
        json!({"session_id": "sess-x", "subagents": [{"id": "a"}], "label": 5}),
        json!({"profile": 5, "subagents": [{"id": "a"}]}),
    ] {
        assert!(call("spawn_tree.save", params.clone()).await.is_err(), "{params}");
    }
    for params in [
        json!({}),
        json!({"path": ""}),
        json!({"path": "   "}),
        json!({"path": 5}),
        json!({"path": null}),
        json!({"profile": 5, "path": first_path.clone()}),
    ] {
        assert!(call("spawn_tree.load", params.clone()).await.is_err(), "{params}");
    }
    assert!(call("spawn_tree.list", json!({"limit": "abc"})).await.is_err());
    assert!(call("spawn_tree.list", json!({"limit": true})).await.is_err());
    let listed_after = call("spawn_tree.list", json!({"session_id": "sess-x"})).await.unwrap();
    assert_eq!(listed_after["entries"].as_array().unwrap().len(), 1);
    gateway.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reload_env_isolates_profiles_and_never_changes_the_process() {
    const KEY: &str = "MERCURY_RELOAD_ENV_FIXTURE_FIRST";
    let parent = std::env::var_os(KEY);
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let a = Gateway::start(GatewayConfig::new(first.path(), config.clone())).await.unwrap();
    let b = Gateway::start(GatewayConfig::new(second.path(), config)).await.unwrap();
    let chat = a.shared.library.create_session(None, None).unwrap();
    let local = peer(true);
    let remote = peer(false);
    let reload = async |shared: &Arc<Shared>, params: Value, peer: &Peer| {
        shared.dispatch("reload.env", &params, peer).await
    };

    assert_eq!(reload(&a.shared, json!({}), &local).await.unwrap(), json!({"updated":0}));
    for invalid in [json!({"bogus":true}), json!({"session_id":5}), json!({"profile":"foreign"}),
                    json!({"session_id":chat.id})] {
        assert!(reload(&b.shared, invalid, &local).await.is_err());
    }

    std::fs::write(first.path().join(".env"), format!("{KEY}=first\n")).unwrap();
    std::fs::write(second.path().join(".env"), format!("{KEY}=second\n")).unwrap();
    let scoped = json!({"profile":a.shared.profile_name, "session_id":chat.id});
    let (left, right) = tokio::join!(
        reload(&a.shared, scoped, &local),
        reload(&b.shared, json!({"profile":null,"session_id":null}), &remote),
    );
    assert_eq!(left.unwrap(), json!({"updated":1}));
    assert_eq!(right.unwrap(), json!({"updated":1}));
    assert_eq!(std::env::var_os(KEY), parent);

    std::fs::write(first.path().join(".env"), format!("{KEY}='rotated value'\nSECOND=added\nBAD=a\0b\n")).unwrap();
    let (x, y) = tokio::join!(
        reload(&a.shared, json!({}), &local),
        reload(&a.shared, json!({}), &remote),
    );
    let mut results = [x.unwrap(), y.unwrap()];
    results.sort_by_key(|result| result["updated"].as_u64());
    assert_eq!(results, [json!({"updated":0}), json!({"updated":2})]);
    assert_eq!(reload(&b.shared, json!({}), &local).await.unwrap(), json!({"updated":0}));
    assert_eq!(mercury_engine::shell::dotenv_values(first.path())[KEY], "rotated value");
    assert_eq!(mercury_engine::shell::dotenv_values(second.path())[KEY], "second");
    assert_eq!(std::env::var_os(KEY), parent);
    a.shutdown().await.unwrap();
    b.shutdown().await.unwrap();
}

#[tokio::test]
async fn projects_delete_and_project_sessions_match_the_stored_state() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path().join("data"), config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
    let folder = dir.path().join("Design");
    fs::create_dir(&folder).unwrap();
    let made = call("projects.create", json!({"name":"Design work","folders":[folder],"use":true})).await.unwrap();
    let id = made["project"]["id"].as_str().unwrap().to_owned();
    let chat = shared.library.create_session(Some(&id), Some("Project chat")).unwrap();

    let node = call("projects.project_sessions", json!({"project_id":id})).await.unwrap()["project"].clone();
    assert_eq!(node["id"], id);
    assert_eq!(node["label"], "Design work");
    assert_eq!(node["sessionCount"].as_u64(), Some(1));
    assert_eq!(node["sessionIds"][0], chat.id);
    assert_eq!(node["repos"][0]["groups"][0]["sessions"][0]["id"], chat.id);
    assert_eq!(node["repos"][0]["groups"][0]["sessions"][0]["title"], "Project chat");
    assert_eq!(call("projects.project_sessions", json!({"project_id":"project-missing"})).await.unwrap()["project"], json!(null));
    assert!(call("projects.project_sessions", json!({})).await.is_err());

    // Detaching only the catalog entry strands a project-bound memory source.
    let mut saved = Settings {
        memory_binding: Some(CaptureBinding {
            profile_id: shared.profile_id.clone(), principal_id: "owner".into(),
            project_id: Some(id.clone()), rel_id: "rel".into(), phy_id: "phy".into(),
        }),
        ..Settings::default()
    };
    saved.save(&chat.directory).unwrap();
    assert!(call("projects.delete", json!({"id":id})).await.is_err());
    assert_eq!(shared.library.session(&chat.id).unwrap().project_id.as_deref(), Some(id.as_str()));
    assert_eq!(shared.library.selected_project().unwrap().unwrap().id, id);
    saved.memory_binding = None;
    saved.cwd = Some(folder.clone());
    saved.save(&chat.directory).unwrap();
    assert!(call("projects.delete", json!({"id":id})).await.is_err());
    saved.cwd = None;
    saved.save(&chat.directory).unwrap();

    let deleted = call("projects.delete", json!({"id":id})).await.unwrap();
    assert_eq!(deleted["projects"], json!([]));
    assert_eq!(deleted["active_id"], json!(null));
    assert!(call("projects.get", json!({"id":id})).await.is_err());
    assert!(call("projects.delete", json!({"id":id})).await.is_err());
    // The chat survives, detached from the deleted project.
    assert_eq!(shared.library.session(&chat.id).unwrap().project_id, None);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn project_sessions_reads_the_catalog_once() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        base_url: "http://127.0.0.1:1/v1".into(),
        model: "fixture".into(),
        api_key: String::new(),
        ..Default::default()
    };
    let mut gateway_config = GatewayConfig::new(dir.path().join("data"), config);
    gateway_config.manual_memory_capture = true;
    let gateway = Gateway::start(gateway_config).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
    let folder = dir.path().join("Design");
    fs::create_dir(&folder).unwrap();
    let made = call(
        "projects.create",
        json!({"name":"Design work","folders":[folder],"use":true}),
    )
    .await
    .unwrap();
    let id = made["project"]["id"].as_str().unwrap().to_owned();
    shared.library.create_session(Some(&id), Some("Project chat")).unwrap();
    let root = shared.library.root().to_path_buf();
    let reads = |root: &std::path::Path| mercury_library::catalog_read_count(root);

    mercury_library::reset_catalog_read_count(&root);
    let node = call("projects.project_sessions", json!({"project_id":id}))
        .await
        .unwrap()["project"]
        .clone();
    assert_eq!(node["id"], id);
    assert_eq!(node["sessionCount"].as_u64(), Some(1));
    assert_eq!(reads(&root), 1, "projects.project_sessions");

    mercury_library::reset_catalog_read_count(&root);
    let missing = call("projects.project_sessions", json!({"project_id":"project-missing"}))
        .await
        .unwrap();
    assert_eq!(missing["project"], json!(null));
    assert_eq!(reads(&root), 1, "unknown project");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn projects_archive_and_restore_match_the_stored_state() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path().join("data"), config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
    let folder = dir.path().join("Design");
    fs::create_dir(&folder).unwrap();
    let made = call("projects.create", json!({"name":"Design work","folders":[folder],"use":true})).await.unwrap();
    let id = made["project"]["id"].as_str().unwrap().to_owned();
    assert_eq!(made["project"]["archived"], json!(false));
    let chat = shared.library.create_session(Some(&id), Some("Project chat")).unwrap();

    let archived = call("projects.archive", json!({"id":id})).await.unwrap();
    assert_eq!(archived["projects"].as_array().unwrap().len(), 1);
    assert_eq!(archived["projects"][0]["id"], id);
    assert_eq!(archived["projects"][0]["archived"], json!(true));
    assert_eq!(archived["active_id"], id);
    assert_eq!(call("projects.get", json!({"id":id})).await.unwrap()["project"]["archived"], json!(true));
    // The chat stays linked to the archived project, unlike a deletion.
    assert_eq!(shared.library.session(&chat.id).unwrap().project_id, Some(id.clone()));
    assert_eq!(call("projects.project_sessions", json!({"project_id":id})).await.unwrap()["project"]["sessionCount"], json!(1));

    let restored = call("projects.archive", json!({"id":id,"restore":true})).await.unwrap();
    assert_eq!(restored["projects"][0]["archived"], json!(false));
    assert_eq!(call("projects.get", json!({"id":id})).await.unwrap()["project"]["archived"], json!(false));

    let missing = call("projects.archive", json!({"id":"project-missing"})).await.unwrap_err();
    assert_eq!(missing.code, 4004);
    assert!(call("projects.archive", json!({})).await.is_err());
    // A non-local peer may look, and may not archive.
    let other = peer(false);
    assert!(shared.dispatch("projects.archive", &json!({"id":id}), &other).await.is_err());
    assert!(shared.dispatch("projects.list", &json!({}), &other).await.is_ok());
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn approval_mode_hint_is_private_to_the_requesting_session_owner() {
    let root = tempfile::tempdir().unwrap();
    let gateway = Gateway::start(GatewayConfig::new(root.path(), Config::default())).await.unwrap();
    let shared = &gateway.shared;
    let owner = peer(true);
    let reader = peer(false);
    let created = shared.dispatch("session.create", &json!({"title":"Policy"}), &owner).await.unwrap();
    let target = json!({"session_id":created["session_id"]});
    for (client, editable) in [(&owner, true), (&reader, false)] {
        let snapshot = shared.dispatch("session.resume", &target, client).await.unwrap();
        assert_eq!(snapshot["info"]["approval_mode"], "smart");
        assert_eq!(snapshot["info"]["approval_mode_editable"], editable);
        let info = shared.dispatch("session.info", &target, client).await.unwrap();
        assert_eq!(info["approval_mode_editable"], editable);
    }
    let change = json!({"key":"approval_mode","value":"manual"});
    assert!(shared.dispatch("config.set", &change, &reader).await.is_err());
    shared.dispatch("config.set", &change, &owner).await.unwrap();
    let session = shared.resolve(&target).await.unwrap();
    assert!(shared.info(&session).get("approval_mode_editable").is_none());
    assert_eq!(shared.info(&session)["approval_mode"], "manual");
    let mut bot = lock(&session.summary).clone();
    bot.bot = Some("operator".into());
    let mut info = json!({});
    approval_hint(&mut info, &owner, &bot, &lock(&session.settings));
    assert_eq!(info["approval_mode_editable"], false);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn config_get_and_set_roundtrip_settings_keys() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    // Existing keys, including the provider model and a dotted path.
    assert_eq!(call("config.get", json!({"key":"provider_routing"})).await.unwrap()["value"], Value::Null);
    let route = json!({"only":["vendor-a"]});
    assert_eq!(call("config.set", json!({"key":"provider_routing","value":route})).await.unwrap()["value"], route);
    assert!(call("config.set", json!({"key":"mcp_server_settings","value":{"https://example.org/mcp":{"sampling":{"typo":true}}}})).await.is_err());
    assert_eq!(call("config.get", json!({"key":"mcp_server_settings"})).await.unwrap()["value"], json!({}));
    assert_eq!(call("config.get", json!({"key":"model"})).await.unwrap(), json!({"key":"model","value":"fixture"}));
    assert_eq!(call("config.get", json!({"key":"approval_mode"})).await.unwrap()["value"], "smart");
    assert_eq!(call("config.get", json!({"key":"delegation.default_role"})).await.unwrap()["value"], "default");
    assert_eq!(call("config.get", json!({"path":"personality"})).await.unwrap()["value"], "default");
    // Missing and malformed keys are invalid, never a guessed default.
    assert!(call("config.get", json!({"key":"terminal.backend"})).await.is_err());
    assert!(call("config.get", json!({"key":"nope"})).await.is_err());
    assert!(call("config.get", json!({})).await.is_err());

    // Set persists through the settings update and reads back, flat and dotted.
    assert_eq!(call("config.set", json!({"key":"approval_mode","value":"off"})).await.unwrap(),
        json!({"key":"approval_mode","value":"off"}));
    assert_eq!(call("config.get", json!({"key":"approval_mode"})).await.unwrap()["value"], "off");
    assert_eq!(call("config.set", json!({"key":"memory_shared_project_rels.ws1","value":"/tmp/ws"})).await.unwrap()["value"], "/tmp/ws");
    assert_eq!(call("config.get", json!({"key":"memory_shared_project_rels.ws1"})).await.unwrap()["value"], "/tmp/ws");

    // Sibling keys in the same map survive concurrent writes: the edit
    // happens against settings re-read inside the settings lock.
    for round in 0..10 {
        let params_a = json!({"key":format!("memory_shared_project_rels.race_a{round}"),"value":"a"});
        let params_b = json!({"key":format!("memory_shared_project_rels.race_b{round}"),"value":"b"});
        let a = shared.dispatch("config.set", &params_a, &local);
        let b = shared.dispatch("config.set", &params_b, &local);
        let (a, b) = tokio::join!(a, b);
        a.unwrap();
        b.unwrap();
        assert_eq!(call("config.get", json!({"key":format!("memory_shared_project_rels.race_a{round}")})).await.unwrap()["value"], "a");
        assert_eq!(call("config.get", json!({"key":format!("memory_shared_project_rels.race_b{round}")})).await.unwrap()["value"], "b");
    }
    assert_eq!(call("config.get", json!({"key":"memory_shared_project_rels.ws1"})).await.unwrap()["value"], "/tmp/ws");

    // A supported field omitted while unset can still be saved first.
    let fallbacks = json!([{"provider":"chat","model":"fixture-model"}]);
    assert_eq!(call("config.set", json!({"key":"fallback_providers","value":fallbacks})).await.unwrap()["value"], fallbacks);
    assert_eq!(call("config.get", json!({"key":"fallback_providers"})).await.unwrap()["value"], fallbacks);
    let delegation = json!([{"provider":"chat","model":"fixture-model-2"}]);
    assert_eq!(call("config.set", json!({"key":"delegation_fallback_providers","value":delegation})).await.unwrap()["value"], delegation);
    // Clearing an unknown nested key is an error, never a silent success:
    // serde drops unknown fields, so the ack must not generalize.
    assert_eq!(call("config.set", json!({"key":"memory_embedding","value":{"endpoint_id":"fixture","dimensions":1536}})).await.unwrap()["key"], "memory_embedding");
    assert!(call("config.set", json!({"key":"memory_embedding.typo","value":null})).await.is_err());
    assert!(call("config.set", json!({"key":"memory_embedding.typo","value":"x"})).await.is_err());
    assert!(call("config.set", json!({"key":"memory_embedding","value":{"endpoint_id":"fixture","dimensions":1536,"typo":1}})).await.is_err());
    // Clearing a supported field saves and is acknowledged with null,
    // and reading the cleared field back is null rather than unknown.
    assert_eq!(call("config.set", json!({"key":"fallback_providers","value":null})).await.unwrap(),
        json!({"key":"fallback_providers","value":null}));
    assert_eq!(call("config.get", json!({"key":"fallback_providers"})).await.unwrap()["value"], Value::Null);
    assert_eq!(call("config.get", json!({"key":"delegation_fallback_providers"})).await.unwrap()["value"], json!([{"provider":"chat","model":"fixture-model-2"}]));

    // Unknown, reserved, read-only, and invalid values are rejected unchanged.
    assert!(call("config.set", json!({"key":"terminal.backend","value":"docker"})).await.is_err());
    assert!(call("config.set", json!({"key":"settings_version","value":9})).await.is_err());
    assert!(call("config.set", json!({"key":"model","value":"other"})).await.is_err());
    assert!(call("config.set", json!({"key":"approval_mode","value":"bogus"})).await.is_err());
    assert_eq!(call("config.get", json!({"key":"approval_mode"})).await.unwrap()["value"], "off");

    // Writes need the private local client; reads do not.
    let remote = peer(false);
    assert!(shared.dispatch("config.set", &json!({"key":"approval_mode","value":"smart"}), &remote).await.is_err());
    assert!(shared.dispatch("config.get", &json!({"key":"approval_mode"}), &remote).await.is_ok());
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn tools_show_lists_registered_tools_with_their_settings_state() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
    let shown = call("tools.show", json!({})).await.unwrap();
    assert_eq!(shown["total"], 19);
    let advertised_tools = ["terminal", "process_manage", "memory", "delegate_task", "read_channel_attachment", "patch"];
    for advertised in advertised_tools {
        assert!(shown["sections"].as_array().unwrap().iter()
            .flat_map(|s| s["tools"].as_array().into_iter().flatten())
            .any(|t| t["name"] == advertised), "{advertised} missing from tools.show listing");
        let one = call("tools.show", json!({"name": advertised})).await.unwrap();
        assert_eq!(one["total"], 1, "{advertised}");
        assert_eq!(one["sections"][0]["tools"][0]["name"], advertised);
        assert_eq!(one["sections"][0]["tools"][0]["parameters"]["type"], "object", "{advertised}");
        assert_eq!(one["sections"][0]["tools"][0]["enabled"], true, "{advertised}");
    }
    let listed = |shown: &Value, name: &str| -> Value {
        shown["sections"].as_array().unwrap().iter()
            .flat_map(|s| s["tools"].as_array().into_iter().flatten())
            .find(|t| t["name"] == name).cloned().unwrap_or_else(|| panic!("{name} missing"))
    };
    let vision = listed(&shown, "vision_analyze");
    assert_eq!(vision["route"]["state"], "available");
    assert_eq!(vision["route"]["capability"], "vision");
    assert_eq!(vision["route"]["provider"], "127.0.0.1");
    assert_eq!(vision["route"]["model"], "fixture");
    assert_eq!(vision["route"]["entitlement"], "entitled");
    assert_eq!(vision["route"]["fallback"], "none");
    assert_eq!(listed(&shown, "web_search")["route"]["state"], "unconfigured");
    assert_eq!(listed(&shown, "web_extract")["route"]["state"], "unconfigured");
    assert_eq!(listed(&shown, "image_generate")["route"]["state"], "disabled");
    assert_eq!(listed(&shown, "text_to_speech")["route"]["state"], "unconfigured");
    for (tool, group) in [("web_search", "web"), ("image_generate", "media")] {
        let one = call("tools.show", json!({"name":tool})).await.unwrap();
        assert_eq!(one["sections"][0]["name"], group);
    }
    // A route's switch is reflected by the next listing, not cached.
    let disabled = call("tools.configure", json!({"action":"disable","names":["vision_analyze"]})).await.unwrap();
    assert_eq!(disabled["changed"], json!(["vision_analyze"]));
    let vision = call("tools.show", json!({"name":"vision_analyze"})).await.unwrap();
    assert_eq!(vision["sections"][0]["tools"][0]["enabled"], false);
    assert_eq!(vision["sections"][0]["tools"][0]["route"]["state"], "disabled");
    call("tools.configure", json!({"action":"enable","names":["vision_analyze"]})).await.unwrap();
    let file = shown["sections"].as_array().unwrap().iter().find(|s| s["name"] == "file").unwrap();
    let read = file["tools"].as_array().unwrap().iter().find(|t| t["name"] == "read_file").unwrap();
    assert_eq!(read["description"], "Read a UTF-8 text file inside the workspace with line numbers and pagination.");
    assert_eq!(read["parameters"]["type"], "object");
    assert_eq!(read["enabled"], true);
    let one = call("tools.show", json!({"name": "read_file"})).await.unwrap();
    assert_eq!(one["total"], 1);
    assert_eq!(one["sections"][0]["name"], "file");
    assert_eq!(one["sections"][0]["tools"][0]["name"], "read_file");
    let error = call("tools.show", json!({"id": "no_such_tool"})).await.unwrap_err();
    assert_eq!(error.code, 4004);
    assert_eq!(error.data["reason"], "not_found");
    fs::write(shared.library.root().join("agent-settings.json"), json!({"file_tools": false}).to_string()).unwrap();
    let one = call("tools.show", json!({"tool": "read_file"})).await.unwrap();
    assert_eq!(one["sections"][0]["tools"][0]["enabled"], false);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn tools_configure_persists_toolset_changes_tools_show_reflects() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    // Disabling a toolset persists and tools.show reads it back disabled.
    let configured = call("tools.configure", json!({"action":"disable","names":["file"]})).await.unwrap();
    assert_eq!(configured["changed"], json!(["file"]));
    assert_eq!(configured["reset"], false);
    assert_eq!(configured["info"], Value::Null);
    assert_eq!(configured["missing_servers"], json!([]));
    assert_eq!(configured["unknown"], json!([]));
    assert!(!configured["enabled_toolsets"].as_array().unwrap().iter().any(|name| name == "file"));
    let one = call("tools.show", json!({"name": "read_file"})).await.unwrap();
    assert_eq!(one["sections"][0]["tools"][0]["enabled"], false);
    let listed = call("tools.list", json!({})).await.unwrap();
    let file = listed["toolsets"].as_array().unwrap().iter().find(|ts| ts["name"] == "file").unwrap();
    assert_eq!(file["enabled"], false);

    let patch = call("tools.show", json!({"name":"patch"})).await.unwrap();
    assert_eq!(patch["sections"][0]["name"], "file");
    assert_eq!(patch["sections"][0]["tools"][0]["enabled"], false);
    let patch = call("tools.configure", json!({"action":"enable","names":["patch"]})).await.unwrap();
    assert_eq!(patch["changed"], json!(["patch"]));
    assert!(ProfileSettings::load(shared.library.root()).unwrap().file_tools);
    call("tools.configure", json!({"action":"disable","names":["patch"]})).await.unwrap();

    // Enabling by tool name re-enables its toolset.
    let configured = call("tools.configure", json!({"action":"enable","names":["read_file"]})).await.unwrap();
    assert_eq!(configured["changed"], json!(["read_file"]));
    assert!(configured["enabled_toolsets"].as_array().unwrap().iter().any(|name| name == "file"));
    let one = call("tools.show", json!({"name": "read_file"})).await.unwrap();
    assert_eq!(one["sections"][0]["tools"][0]["enabled"], true);

    // Unknown names, bad actions, and empty targets are rejected unchanged.
    assert!(call("tools.configure", json!({"action":"disable","names":["unknown_toolset"]})).await.is_err());
    assert!(call("tools.configure", json!({"action":"toggle","names":["file"]})).await.is_err());
    assert!(call("tools.configure", json!({"action":"disable","names":[]})).await.is_err());
    assert!(call("tools.configure", json!({"action":"disable","names":["terminal","unknown_toolset"]})).await.is_err());
    let listed = call("tools.list", json!({})).await.unwrap();
    let terminal = listed["toolsets"].as_array().unwrap().iter().find(|ts| ts["name"] == "terminal").unwrap();
    assert_eq!(terminal["enabled"], true);

    // Unknown MCP servers are reported, not applied; writes need the private client.
    let configured = call("tools.configure", json!({"action":"disable","names":["no_such_server:some_tool"]})).await.unwrap();
    assert_eq!(configured["changed"], json!([]));
    assert_eq!(configured["missing_servers"], json!(["no_such_server"]));
    let remote = peer(false);
    let denied = shared.dispatch("tools.configure", &json!({"action":"disable","names":["file"]}), &remote).await.unwrap_err();
    assert_eq!(denied.code, 4403);
    gateway.shutdown().await.unwrap();
}

#[test]
fn absolute_completions_ignore_names_in_the_current_directory() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("only-in-review-directory"),"").unwrap();
    let rows = complete_path(dir.path(),"/only-in-review-directory");
    assert!(rows.is_empty());
}

#[tokio::test]
async fn streamed_snapshot_and_replay_cover_every_delta_once() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let shared = &gateway.shared;
    let id = shared.library.create_session(None, None).unwrap().id;
    let session = shared.session(&id).await.unwrap();
    let client = peer(true);
    let mut stream = TurnStream {
        first_tool_feedback: None, unattended: false, silence_eligible: false, hold: crate::reply_hold::ReplyHold::for_turn(false), approval_context: None, id: "turn".into(),
        identity: EffectIdentity {
            profile: shared.profile_id.clone(), session: id.clone(), workspace: None,
            actor: EffectActor::operator(None), execution_generation: 0, route_generation: Some(1),
        },
        segment: 0, offset: 0, sealed: Default::default(), tools: Default::default(), results: Default::default(),
    };
    let cancel = CancellationToken::new();
    let history = |text: &str| serde_json::from_value(json!({"version":1,"turns":[{
        "prompt":"hello","model":"fixture","entries":[{"role":"assistant","text":text,"calls":[]}],
        "status":{"state":"running"}}]})).unwrap();
    shared.handle_event(&session, Event::Snapshot(history("")), &mut stream, &cancel);
    shared.handle_event(&session, Event::Text("🌱".into()), &mut stream, &cancel);
    let first = shared.snapshot(&session, &client, false);
    assert_eq!(first["messages"][1]["text"], "🌱");
    assert_eq!(first["native_history"]["turns"][0]["entries"][0]["text"], "🌱");
    shared.handle_event(&session, Event::Snapshot(history("🌱")), &mut stream, &cancel);
    shared.handle_event(&session, Event::Text(" grows".into()), &mut stream, &cancel);
    let replay = shared.replay(&json!({
        "session_id":id,"last_sequence":first["last_sequence"],"replay_epoch":first["replay_epoch"]
    }), &client).await.unwrap();
    assert_eq!(replay["count"], 1);
    let unqualified = shared.replay(&json!({"session_id":id,"last_sequence":first["last_sequence"]}), &client).await.unwrap();
    assert_eq!(unqualified["snapshot_required"], true);
    assert_eq!(unqualified["events"], json!([]));
    let final_snapshot = shared.snapshot(&session, &client, false);
    assert_eq!(final_snapshot["messages"][1]["text"], "🌱 grows");
    assert_eq!(final_snapshot["last_sequence"], replay["last_sequence"]);
    assert_eq!(stream.offset, 8);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn snapshot_info_and_revision_describe_the_same_state() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let id = gateway.shared.library.create_session(None, None).unwrap().id;
    let session = gateway.shared.session(&id).await.unwrap();
    let revision = lock(&session.view).revision;
    lock(&session.config).model = revision.to_string();
    let stop = CancellationToken::new();
    let writer = std::thread::spawn({
        let stop = stop.clone();
        let session = session.clone();
        move || while !stop.is_cancelled() {
            let mut config = lock(&session.config);
            let mut view = lock(&session.view);
            view.revision += 1;
            config.model = view.revision.to_string();
        }
    });
    let client = peer(true);
    let consistent = (0..500).all(|_| {
        let snapshot = gateway.shared.snapshot(&session, &client, false);
        snapshot["info"]["model"] == snapshot["revision"].to_string()
    });
    stop.cancel();
    writer.join().unwrap();
    assert!(consistent, "snapshot returned the model from a different revision");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn cache_maintenance_is_private_and_a_cold_read_does_not_bill() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        base_url: "http://127.0.0.1:1/anthropic".into(), model: "fixture".into(),
        api_key: "fake-cache-key".into(), ..Default::default()
    };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;
    let created = call("session.create", json!({"source":"gui"})).await.unwrap();
    let session = json!({"session_id":created["session_id"]});
    call("session.resume", session.clone()).await.unwrap();
    let action = json!({"session_id":created["session_id"], "action":"keep_alive"});
    let error = gateway.shared.dispatch("session.compress", &action, &peer(false)).await.unwrap_err();
    assert_eq!(error.code, 4403);
    let before = call("session.usage", session.clone()).await.unwrap();
    assert_eq!(before["prompt_cache"]["state"], "cold");
    assert_eq!(before["keep_alives"], 0);
    assert_eq!(call("session.compress", action.clone()).await.unwrap()["sent"], false);
    assert_eq!(call("session.usage", session).await.unwrap(), before);
    gateway.shared.admission_paused.cancel();
    assert_eq!(call("session.compress", action).await.unwrap_err().code, 4001);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn model_options_report_the_catalog_authentication_outcome() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = Router::new()
        .route("/accepted/models", get(|| async { axum::Json(json!({"data":[{"id":"fixture"}]})) }))
        .route("/refused/models", get(|| async { StatusCode::UNAUTHORIZED }))
        .route("/unavailable/models", get(|| async { StatusCode::SERVICE_UNAVAILABLE }));
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    for (route, authenticated) in [("accepted", Some(true)), ("refused", Some(false)), ("unavailable", None)] {
        let config = Config { base_url: format!("http://{address}/{route}"), model: "fixture".into(), api_key: "fixture".into(), ..Default::default() };
        let profile = tempfile::tempdir().unwrap();
        let gateway = Gateway::start(GatewayConfig::new(profile.path(), config)).await.unwrap();
        let options = gateway.shared.dispatch("model.options", &json!({}), &peer(true)).await.unwrap();
        assert_eq!(options["providers"][0]["authenticated"], json!(authenticated), "{route}");
        gateway.shutdown().await.unwrap();
    }
    server.abort();
}

#[tokio::test]
async fn bot_relay_doors_move_mail_between_the_mailbox_files() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
    call("profiles.create", json!({"name":"work"})).await.unwrap();
    call("profiles.create", json!({"name":"other"})).await.unwrap();
    let root = dir.path().to_path_buf();
    let relay = root.join("bot_relay");

    // roster.sync drops invalid rows, dedupes first-wins, and replaces the file.
    let synced = call("bot_relay.roster.sync", json!({"agents":[
        {"profile":"default","handle":"hermes","connection_id":"conn-a","title":"First"},
        {"profile":"work","handle":"@workbot","connection_id":"conn-b","title":"Work bot"},
        {"profile":"default","handle":"hermes","connection_id":"conn-a","title":"Duplicate"},
        {"profile":"nohandle","connection_id":"conn-c"},
        {"profile":5,"handle":"numeric","connection_id":"conn-d"},
        {"profile":"../escape","handle":"escape","connection_id":"conn-e"},
        {"handle":"orphan","connection_id":"conn-f"},
        "not-a-row",
    ]})).await.unwrap();
    assert_eq!(synced, json!({"count":2}));
    let roster: Value = serde_json::from_str(&fs::read_to_string(relay.join("remote_roster.json")).unwrap()).unwrap();
    assert_eq!(roster["agents"].as_array().unwrap().len(), 2);
    assert_eq!(roster["agents"][0]["title"], "First");
    assert_eq!(roster["agents"][1]["handle"], "workbot");
    assert!(roster["updated_at"].as_i64().unwrap() > 0);
    assert_eq!(call("bot_relay.roster.sync", json!({"agents":[]})).await.unwrap(), json!({"count":0}));

    // outbox.drain claims parseable envelopes once; the unparseable file is
    // claimed too (upstream renames before parsing) but never returned.
    fs::create_dir_all(relay.join("outbox")).unwrap();
    let env = json!({"id":"env-1","from_profile":"work","from_handle":"work","target_connection":"conn-a","target_profile":"default","target_handle":"hermes","message":"hi there"});
    fs::write(relay.join("outbox/env-1.json"), env.to_string()).unwrap();
    fs::write(relay.join("outbox/broken.json"), "{not json").unwrap();
    let drained = call("bot_relay.outbox.drain", json!({})).await.unwrap();
    assert_eq!(drained["envelopes"].as_array().unwrap().len(), 1);
    assert_eq!(drained["envelopes"][0]["id"], "env-1");
    assert!(relay.join("claimed/env-1.json").is_file());
    assert!(relay.join("claimed/broken.json").is_file());
    assert_eq!(call("bot_relay.outbox.drain", json!({})).await.unwrap()["envelopes"].as_array().unwrap().len(), 0);

    // deliver queues an inbox envelope in the target home plus a sender
    // receipt; "hermes" is the default alias. No agent is claimed to run.
    let first = "0123456789abcdef0123456789abcdef";
    let receipt = call("bot_relay.deliver", json!({"id":first,"profile":"hermes","message":"Message from 🤖 Work (@work): first hello","from_profile":"work","from_handle":"work","from_connection":"conn-b"})).await.unwrap();
    assert_eq!(receipt["status"], "queued");
    assert_eq!(receipt["delivery_id"], first);
    assert!(Path::new(receipt["profile_home"].as_str().unwrap()).join(format!("bot_relay/inbox/{first}.json")).is_file());
    assert_eq!(receipt["session_id"], "");
    assert_eq!(receipt["admission_id"], Value::Null);
    assert_eq!(receipt["message"], "Message from 🤖 Work (@work): first hello");
    let inbox: Value = serde_json::from_str(&fs::read_to_string(relay.join(format!("inbox/{first}.json"))).unwrap()).unwrap();
    assert_eq!(inbox["profile"], "default");
    assert_eq!(inbox["from_handle"], "work");
    assert_eq!(inbox["from_connection"], "conn-b");
    let ledger: Value = serde_json::from_str(&fs::read_to_string(root.join(format!("runtime/bot_live_delivery/{first}.json"))).unwrap()).unwrap();
    assert_eq!(ledger["author"]["id"], "bot:work");
    assert_eq!(ledger["status"], "queued");

    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    let second = "fedcba9876543210fedcba9876543210";
    call("bot_relay.deliver", json!({"id":second,"profile":"other","message":"second hello","from_profile":"work"})).await.unwrap();
    assert!(root.join(format!("profiles/other/bot_relay/inbox/{second}.json")).is_file());

    // bot_delivery.list reads the sender's receipts newest first.
    let listed = call("bot_delivery.list", json!({"profile":"work"})).await.unwrap();
    assert_eq!(listed["sender"], "work");
    let rows = listed["deliveries"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["delivery_id"], second);
    assert_eq!(rows[0]["target"], "other");
    assert_eq!(rows[0]["target_handle"], "other");
    assert_eq!(rows[0]["state"], "queued");
    assert_eq!(rows[0]["preview"], "second hello");
    assert!(rows[0]["since"].as_f64().unwrap() > 0.0);
    assert_eq!(rows[1]["delivery_id"], first);
    assert_eq!(rows[1]["target"], "default");
    assert_eq!(rows[1]["target_handle"], "hermes");
    assert_eq!(rows[1]["preview"], "first hello");
    assert_eq!(call("bot_delivery.list", json!({})).await.unwrap()["deliveries"].as_array().unwrap().len(), 0);
    let listed_default = call("bot_delivery.list", json!({})).await.unwrap();
    assert_eq!(listed_default["sender"], "default");
    // Canonical non-local peers keep the doors (upstream's Desktop socket); none is PRIVATE-gated.
    assert!(shared.dispatch("bot_delivery.list", &json!({"profile":"work"}), &peer(false)).await.is_ok());

    let unknown = call("bot_delivery.list", json!({"profile":"ghost"})).await.unwrap_err();
    assert_eq!(unknown.code, 4092);
    assert_eq!(unknown.data["reason"], "unknown_profile");
    let unknown = call("bot_relay.deliver", json!({"id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","profile":"ghost","message":"boo"})).await.unwrap_err();
    assert_eq!(unknown.code, 4092);
    assert_eq!(unknown.data["reason"], "unknown_profile");
    assert_eq!(call("bot_relay.deliver", json!({"id":"xyz","profile":"work","message":"boo"})).await.unwrap_err().code, 4090);
    assert_eq!(call("bot_relay.deliver", json!({"id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","profile":"work"})).await.unwrap_err().code, 4090);

    // reply writes once (the first settled reply stands) and rejects unsafe ids.
    let reply_id = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    assert_eq!(call("bot_relay.reply", json!({"id":reply_id,"reply":"back at you"})).await.unwrap(), json!({"ok":true}));
    let reply: Value = serde_json::from_str(&fs::read_to_string(relay.join(format!("replies/{reply_id}.json"))).unwrap()).unwrap();
    assert_eq!(reply["reply"], "back at you");
    assert!(reply["updated_at"].as_i64().unwrap() > 0);
    call("bot_relay.reply", json!({"id":reply_id,"reply":"changed"})).await.unwrap();
    let again: Value = serde_json::from_str(&fs::read_to_string(relay.join(format!("replies/{reply_id}.json"))).unwrap()).unwrap();
    assert_eq!(again["reply"], "back at you");
    assert_eq!(call("bot_relay.reply", json!({"id":"../escape"})).await.unwrap_err().code, 4094);
    assert_eq!(call("bot_relay.reply", json!({})).await.unwrap_err().code, 4093);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn message_agent_dm_lands_in_bot_delivery_list_and_protocol_is_advertised() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    shared.dispatch("profiles.create", &json!({"name":"work"}), &local).await.unwrap();
    shared.dispatch("profiles.create", &json!({"name":"other"}), &local).await.unwrap();

    let listed = shared.dispatch("profiles.list", &json!({}), &local).await.unwrap();
    assert_eq!(listed["bot_mode_protocol"], true);

    // A DM sent through the engine's shared store (the message_agent tool
    // path) is visible to the existing gateway sender listing.
    let root = dir.path().to_path_buf();
    let sender_home = root.join("profiles/work");
    let mut chain = mercury_engine::bot_relay::DmChain::default();
    let ack = mercury_engine::bot_relay::send_dm(&sender_home, &mut chain, "other", "gateway-visible hello", "", "", true);
    assert_eq!(ack["status"], "queued", "{ack}");
    let deliveries_list = shared.dispatch("bot_delivery.list", &json!({"profile":"work"}), &local).await.unwrap();
    let rows = deliveries_list["deliveries"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["delivery_id"], ack["delivery_id"]);
    assert_eq!(rows[0]["target"], "other");
    assert_eq!(rows[0]["state"], "queued");
    assert_eq!(rows[0]["preview"], "gateway-visible hello");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn bot_relay_cancel_and_settle_withdraw_queued_mail() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
    call("profiles.create", json!({"name":"work"})).await.unwrap();
    call("profiles.create", json!({"name":"other"})).await.unwrap();
    let root = dir.path().to_path_buf();
    let other_home = root.join("profiles/other");
    let receipt_of = |id: &str| -> Value {
        serde_json::from_str(&fs::read_to_string(other_home.join(format!("runtime/bot_live_delivery/{id}.json"))).unwrap()).unwrap()
    };

    // Cancel withdraws only the sender's own queued delivery: the inbox
    // envelope goes, the receipt reads cancelled, and the sender listing
    // shows it as failed/cancelled. Re-cancelling answers finished.
    let first = "a".repeat(32);
    call("bot_relay.deliver", json!({"id":first,"profile":"other","message":"first hello","from_profile":"work"})).await.unwrap();
    assert!(other_home.join(format!("bot_relay/inbox/{first}.json")).is_file());
    let foreign = call("bot_relay.cancel", json!({"id":first,"author_id":"bot:other"})).await.unwrap_err();
    assert_eq!(foreign.code, 4091);
    assert_eq!(foreign.data["reason"], "permission_denied");
    let unproven = call("bot_relay.cancel", json!({"id":first})).await.unwrap_err();
    assert_eq!(unproven.code, 4091);
    let cancelled = call("bot_relay.cancel", json!({"id":first,"author_id":"bot:work"})).await.unwrap();
    assert_eq!(cancelled, json!({"delivery_id":first,"status":"cancelled","receipt_status":"cancelled"}));
    assert!(!other_home.join(format!("bot_relay/inbox/{first}.json")).exists());
    assert_eq!(receipt_of(&first)["status"], "cancelled");
    let listed = call("bot_delivery.list", json!({"profile":"work"})).await.unwrap();
    let rows = listed["deliveries"].as_array().unwrap();
    let row = rows.iter().find(|row| row["delivery_id"] == first).unwrap();
    assert_eq!(row["state"], "failed");
    assert_eq!(row["reason"], "cancelled");
    let again = call("bot_relay.cancel", json!({"id":first,"author_id":"work"})).await.unwrap();
    assert_eq!(again["status"], "finished");
    assert_eq!(again["receipt_status"], "cancelled");

    // A claimed envelope can no longer be withdrawn: stopping is noted
    // on the receipt and the claimed file stays put.
    let second = "b".repeat(32);
    call("bot_relay.deliver", json!({"id":second,"profile":"other","message":"second hello","from_profile":"work"})).await.unwrap();
    assert_eq!(mercury_engine::bot_relay::claim_inbox(&other_home).len(), 1);
    let stopping = call("bot_relay.cancel", json!({"id":second,"from_profile":"work"})).await.unwrap();
    assert_eq!(stopping["status"], "stopping");
    assert_eq!(stopping["receipt_status"], "claimed");
    assert_eq!(receipt_of(&second)["cancel_pending"], true);
    assert!(other_home.join(format!("bot_relay/inbox/claimed/{second}.json")).is_file());

    // Unknown and malformed ids refuse distinctly; an unknown target
    // profile scope answers like the sibling doors.
    let unknown_id = "e".repeat(64);
    let unknown = call("bot_relay.cancel", json!({"id":unknown_id,"author_id":"bot:work"})).await.unwrap_err();
    assert_eq!(unknown.code, 4094);
    assert_eq!(unknown.data["reason"], "not_found");
    assert_eq!(call("bot_relay.cancel", json!({"id":"xyz","author_id":"bot:work"})).await.unwrap_err().code, 4090);
    assert_eq!(call("bot_relay.cancel", json!({"profile":"ghost","id":second,"author_id":"bot:work"})).await.unwrap_err().code, 4092);

    // Settle finalizes a queued delivery as never sent, in the deliver
    // receipt shape; settling the terminal receipt again is a no-op read.
    let third = "c".repeat(32);
    call("bot_relay.deliver", json!({"id":third,"profile":"other","message":"third hello","from_profile":"work"})).await.unwrap();
    let settled = call("bot_relay.settle", json!({"id":third})).await.unwrap();
    assert_eq!(settled["status"], "failed");
    assert_eq!(settled["delivery_id"], third);
    assert_eq!(settled["reason"], "runtime_coordination_required");
    assert_eq!(settled["refused"], true);
    assert_eq!(settled["message"], "third hello");
    assert_eq!(Path::new(settled["profile_home"].as_str().unwrap()).canonicalize().unwrap(), other_home.canonicalize().unwrap());
    assert_eq!(settled["session_id"], "");
    assert_eq!(settled["admission_id"], Value::Null);
    assert!(!other_home.join(format!("bot_relay/inbox/{third}.json")).exists());
    assert_eq!(receipt_of(&third)["status"], "failed");
    let again = call("bot_relay.settle", json!({"id":third,"reason":"cancelled"})).await.unwrap();
    assert_eq!(again["status"], "failed");
    assert_eq!(again["reason"], "runtime_coordination_required");
    let listed = call("bot_delivery.list", json!({"profile":"work"})).await.unwrap();
    let row = listed["deliveries"].as_array().unwrap().iter().find(|row| row["delivery_id"] == third).unwrap().clone();
    assert_eq!(row["state"], "failed");
    assert_eq!(row["reason"], "runtime_coordination_required");

    // The delivery_id alias and an explicit reason ride along; unknown
    // ids and missing ids refuse like cancel's.
    let fourth = "d".repeat(32);
    call("bot_relay.deliver", json!({"id":fourth,"profile":"other","message":"fourth hello","from_profile":"work"})).await.unwrap();
    let settled = call("bot_relay.settle", json!({"delivery_id":fourth,"reason":"coordination_unavailable"})).await.unwrap();
    assert_eq!(settled["reason"], "coordination_unavailable");
    assert_eq!(call("bot_relay.settle", json!({"id":unknown_id})).await.unwrap_err().code, 4094);
    assert_eq!(call("bot_relay.settle", json!({})).await.unwrap_err().code, 4090);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn projects_tree_discovery_and_folders_match_the_contract_shape() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        base_url: "http://127.0.0.1:1/v1".into(),
        model: "fixture".into(),
        api_key: String::new(),
        ..Default::default()
    };
    let gateway = Gateway::start(GatewayConfig::new(dir.path().join("data"), config))
        .await
        .unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
    let site = dir.path().join("Site");
    let docs = dir.path().join("Docs");
    let elsewhere = dir.path().join("Elsewhere");
    for folder in [&site, &docs, &elsewhere] {
        fs::create_dir(folder).unwrap();
    }
    let made = call(
        "projects.create",
        json!({"name":"Site work","folders":[site,docs],"use":true}),
    )
    .await
    .unwrap();
    let id = made["project"]["id"].as_str().unwrap().to_owned();
    assert_eq!(made["project"]["folders"].as_array().unwrap().len(), 2);
    let chat = shared
        .library
        .create_session(Some(&id), Some("Project chat"))
        .unwrap();
    let docs_cwd = fs::canonicalize(&docs).unwrap();
    Settings { cwd: Some(docs_cwd.clone()), ..Default::default() }.save(&chat.directory).unwrap();
    shared.library.touch_session(&chat.id).unwrap();
    let loose = shared
        .library
        .create_session(None, Some("Loose chat"))
        .unwrap();
    shared.library.touch_session(&loose.id).unwrap();

    let assert_docs_chat = |tree: &Value, primary: bool| {
        let node = tree["projects"].as_array().unwrap().iter()
            .find(|node| node["id"] == json!(id)).unwrap();
        assert_eq!(node["previewSessions"][0]["cwd"], json!(docs_cwd));
        assert!(node["previewSessions"][0]["git_repo_root"].is_null());
        let groups = node["repos"][0]["groups"].as_array().unwrap();
        let docs_group = groups.iter().find(|group| group["path"] == json!(docs_cwd)).unwrap();
        assert_eq!(docs_group["sessions"][0]["id"], chat.id);
        assert_eq!(docs_group["isMain"], primary);
        assert!(groups.iter().all(|group| group.get("isKanban").is_none()));
        assert!(groups.iter().filter(|group| group["path"] != json!(docs_cwd))
            .all(|group| group["sessions"].as_array().unwrap().is_empty()));
    };
    assert_docs_chat(&call("projects.tree", json!({})).await.unwrap(), false);
    let site_cwd = fs::canonicalize(&site).unwrap();
    let assert_discovered_counts = |reply: &Value| {
        let repos = reply["repos"].as_array().unwrap();
        let docs_row = repos.iter().find(|row| row["root"] == json!(docs_cwd)).unwrap();
        assert_eq!(docs_row["sessions"], json!(1));
        assert!(docs_row["last_active"].as_f64().unwrap() > 0.0);
        let site_row = repos.iter().find(|row| row["root"] == json!(site_cwd)).unwrap();
        assert_eq!(site_row["sessions"], json!(0));
        assert_eq!(site_row["last_active"].as_f64(), Some(0.0));
    };
    assert_discovered_counts(&call("projects.discover_repos", json!({})).await.unwrap());
    let switched = call("projects.set_primary", json!({"id":id,"path":docs}))
        .await.unwrap();
    assert_eq!(
        switched["project"]["primary_path"],
        json!(fs::canonicalize(&docs).unwrap())
    );
    assert_docs_chat(&call("projects.tree", json!({})).await.unwrap(), true);
    assert_discovered_counts(&call("projects.discover_repos", json!({})).await.unwrap());
    assert!(
        call("projects.set_primary", json!({"id":id,"path":elsewhere}))
            .await
            .is_err()
    );
    assert_eq!(
        call(
            "projects.set_primary",
            json!({"id":"project-missing","path":docs})
        )
        .await
        .unwrap_err()
        .code,
        4004
    );
    let removed = call("projects.remove_folder", json!({"id":id,"path":docs}))
        .await
        .unwrap();
    assert_eq!(removed["project"]["folders"].as_array().unwrap().len(), 1);
    assert_eq!(
        removed["project"]["primary_path"],
        json!(fs::canonicalize(&site).unwrap())
    );
    let unattached = call("projects.remove_folder", json!({"id":id,"path":docs}))
        .await
        .unwrap_err();
    assert_eq!(unattached.code, 4004);
    assert_eq!(unattached.message, "Folder not found in project");
    let readded = call(
        "projects.add_folder",
        json!({"id":id,"path":docs,"label":"Docs","is_primary":true}),
    )
    .await
    .unwrap();
    assert_eq!(readded["project"]["folders"].as_array().unwrap().len(), 2);
    assert!(
        readded["project"]["folders"]
            .as_array()
            .unwrap()
            .iter()
            .any(|folder| folder["is_primary"] == json!(true) && folder["label"] == json!("Docs"))
    );
    call("projects.set_primary", json!({"id":id,"path":site}))
        .await
        .unwrap();

    call("projects.set_active", json!({"id":id})).await.unwrap();
    let tree = call("projects.tree", json!({})).await.unwrap();
    let nodes = tree["projects"].as_array().unwrap();
    let node = nodes
        .iter()
        .find(|node| node["id"] == json!(id))
        .expect("project node")
        .clone();
    assert_eq!(node["label"], json!("Site work"));
    assert_eq!(node["isAuto"], json!(false));
    assert_eq!(node["isNoProject"], json!(false));
    assert_eq!(node["sessionCount"], json!(1));
    assert_eq!(node["sessionIds"], json!([chat.id]));
    assert_eq!(node["previewSessions"][0]["id"], chat.id);
    assert_eq!(node["previewSessions"][0]["title"], json!("Project chat"));
    assert_eq!(node["repos"][0]["groups"].as_array().unwrap().len(), 2);
    assert_eq!(tree["scoped_session_ids"], json!([chat.id]));
    assert_eq!(tree["active_id"], json!(id));
    let home = nodes
        .iter()
        .find(|node| node["isNoProject"] == json!(true))
        .expect("home node");
    assert_eq!(home["label"], json!("Home"));
    assert_eq!(home["sessionIds"], json!([loose.id]));
    assert!(home["previewSessions"][0]["cwd"].is_null());
    assert!(home["previewSessions"][0]["git_repo_root"].is_null());
    let limited = call("projects.tree", json!({"preview_limit":0}))
        .await
        .unwrap();
    let limited_node = limited["projects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["id"] == json!(id))
        .unwrap();
    assert_eq!(limited_node["previewSessions"], json!([]));
    assert_eq!(limited_node["sessionCount"], json!(1));

    shared.library.create_session(Some(&id), Some("Unknown workspace")).unwrap();
    let recorded = call(
        "projects.record_repos",
        json!({"repos":[{"root":elsewhere,"label":"Elsewhere"},{"root":""},{"x":1}]}),
    )
    .await
    .unwrap();
    assert_eq!(recorded["accepted"], json!(true));
    let discovered = call("projects.discover_repos", json!({})).await.unwrap();
    let roots: Vec<&str> = discovered["repos"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|repo| repo["root"].as_str())
        .collect();
    assert!(roots.iter().any(|root| root.ends_with("Site")), "{roots:?}");
    assert!(
        roots.iter().any(|root| root.ends_with("Elsewhere")),
        "{roots:?}"
    );
    assert_discovered_counts(&discovered);
    assert_discovered_counts(&recorded);
    let scanned = call("projects.discover_repos", json!({"scan":true}))
        .await
        .unwrap();
    assert_eq!(scanned["repos"], discovered["repos"]);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn projects_tree_never_rebuckets_archived_project_chats_to_home() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        base_url: "http://127.0.0.1:1/v1".into(),
        model: "fixture".into(),
        api_key: String::new(),
        ..Default::default()
    };
    let gateway = Gateway::start(GatewayConfig::new(dir.path().join("data"), config))
        .await
        .unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
    let site = dir.path().join("Site");
    fs::create_dir(&site).unwrap();
    let made = call("projects.create", json!({"name":"Site work","folders":[site]}))
        .await
        .unwrap();
    let id = made["project"]["id"].as_str().unwrap().to_owned();
    let chat = shared
        .library
        .create_session(Some(&id), Some("Archived project chat"))
        .unwrap();
    shared.library.touch_session(&chat.id).unwrap();
    let loose = shared
        .library
        .create_session(None, Some("Loose chat"))
        .unwrap();
    shared.library.touch_session(&loose.id).unwrap();
    call("projects.archive", json!({"id":id})).await.unwrap();

    let tree = call("projects.tree", json!({})).await.unwrap();
    let text = tree.to_string();
    assert!(!text.contains(&chat.id), "archived chat leaked");
    assert!(!text.contains("Archived project chat"), "archived title leaked");
    assert!(!text.contains(&id), "archived project leaked");
    assert!(text.contains(&loose.id), "loose chat missing");
    assert_eq!(tree["scoped_session_ids"], json!([]));

    let listed = call("projects.project_sessions", json!({"project_id":id}))
        .await
        .unwrap();
    assert_eq!(listed["project"]["sessionIds"], json!([chat.id]));
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn projects_for_cwd_ranks_by_longest_matching_folder() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        base_url: "http://127.0.0.1:1/v1".into(),
        model: "fixture".into(),
        api_key: String::new(),
        ..Default::default()
    };
    let gateway = Gateway::start(GatewayConfig::new(dir.path().join("data"), config))
        .await
        .unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
    let base = fs::canonicalize(dir.path()).unwrap();
    let shallow = base.join("a");
    let deep = shallow.join("b");
    let inside = deep.join("sub");
    fs::create_dir_all(&inside).unwrap();
    let long_other = base.join("a-very-long-nonmatching-folder-for-ranking");
    let wide = call(
        "projects.create",
        json!({"name":"Wide","folders":[shallow,long_other]}),
    )
    .await
    .unwrap();
    let wide_id = wide["project"]["id"].as_str().unwrap().to_owned();
    let deep_made = call(
        "projects.create",
        json!({"name":"Deep","folders":[deep]}),
    )
    .await
    .unwrap();
    let deep_id = deep_made["project"]["id"].as_str().unwrap().to_owned();

    let found = call("projects.for_cwd", json!({"cwd":inside}))
        .await
        .unwrap();
    assert_eq!(found["project"]["id"], json!(deep_id));
    let shallow_found = call("projects.for_cwd", json!({"cwd":shallow}))
        .await
        .unwrap();
    assert_eq!(shallow_found["project"]["id"], json!(wide_id));
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn projects_create_blank_primary_path_falls_back_to_first_folder() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        base_url: "http://127.0.0.1:1/v1".into(),
        model: "fixture".into(),
        api_key: String::new(),
        ..Default::default()
    };
    let gateway = Gateway::start(GatewayConfig::new(dir.path().join("data"), config))
        .await
        .unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
    let folder = dir.path().join("Design");
    fs::create_dir(&folder).unwrap();

    let made = call(
        "projects.create",
        json!({"primary_path":"  ","name":"Design work","folders":[folder],"use":true}),
    )
    .await
    .unwrap();
    assert_eq!(
        made["project"]["primary_path"],
        json!(fs::canonicalize(&folder).unwrap())
    );
    assert_eq!(made["project"]["folders"].as_array().unwrap().len(), 1);

    assert!(
        call("projects.create", json!({"primary_path":"","name":"Nowhere"}))
            .await
            .is_err()
    );
    assert_eq!(shared.library.projects().unwrap().len(), 1);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn mobile_token_can_read_project_tree_but_cannot_change_profile_state() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), Config::from_env())).await.unwrap();
    let mut principal = crate::permissions::Principal::full(gateway.shared.profile_id.clone(), "owner".into());
    principal.socket_auth = Some(crate::permissions::SocketAuth::Ticket);
    let mobile = Peer { canonical: false, provider_admin: true, principal: Some(principal), ..peer(false) };
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &mobile).await;
    let session = gateway.shared.library.create_session(None, Some("Mobile fixture")).unwrap();
    assert_eq!(call("session.most_recent", json!({})).await.unwrap()["session_id"], session.id);
    let tree = call("projects.tree", json!({})).await.unwrap();
    assert!(tree["projects"].is_array());
    for method in ["plugins.manage", "cron.manage"] {
        assert!(call(method, json!({"action":"list"})).await.is_ok(), "{method}");
        assert!(call(method, json!({"action":"remove"})).await.is_err());
    }
    assert!(call("projects.create", json!({"name":"No"})).await.is_err());
    let restricted = Peer { canonical:false, ..peer(false) };
    assert!(gateway.shared.dispatch("projects.tree", &json!({}), &restricted).await.is_err());
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn projects_rpcs_read_the_catalog_once_per_request() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        base_url: "http://127.0.0.1:1/v1".into(),
        model: "fixture".into(),
        api_key: String::new(),
        ..Default::default()
    };
    let mut gateway_config = GatewayConfig::new(dir.path().join("data"), config);
    gateway_config.manual_memory_capture = true;
    let gateway = Gateway::start(gateway_config).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
    let site = dir.path().join("Site");
    fs::create_dir(&site).unwrap();
    let made = call(
        "projects.create",
        json!({"name":"Site work","folders":[site],"use":true}),
    )
    .await
    .unwrap();
    let id = made["project"]["id"].as_str().unwrap().to_owned();
    let chat = shared
        .library
        .create_session(Some(&id), Some("Project chat"))
        .unwrap();
    shared.library.touch_session(&chat.id).unwrap();
    let root = shared.library.root().to_path_buf();
    let reads = |root: &std::path::Path| mercury_library::catalog_read_count(root);

    mercury_library::reset_catalog_read_count(&root);
    call("projects.list", json!({})).await.unwrap();
    assert_eq!(reads(&root), 1, "projects.list");

    mercury_library::reset_catalog_read_count(&root);
    call("projects.list", json!({"workspace_session_id":chat.id}))
        .await
        .unwrap();
    assert_eq!(reads(&root), 1, "projects.list with workspace_session_id");

    mercury_library::reset_catalog_read_count(&root);
    call("projects.tree", json!({})).await.unwrap();
    assert_eq!(reads(&root), 1, "projects.tree");

    mercury_library::reset_catalog_read_count(&root);
    call("projects.discover_repos", json!({})).await.unwrap();
    assert_eq!(reads(&root), 1, "projects.discover_repos");

    let elsewhere = dir.path().join("Elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    mercury_library::reset_catalog_read_count(&root);
    call(
        "projects.record_repos",
        json!({"repos":[{"root":elsewhere,"label":"Side work"}]}),
    )
    .await
    .unwrap();
    assert_eq!(reads(&root), 2, "projects.record_repos writes once and reads once");

    mercury_library::reset_catalog_read_count(&root);
    let repos = call("projects.discover_repos", json!({})).await.unwrap();
    assert_eq!(reads(&root), 1, "projects.discover_repos after recording");
    let elsewhere_root = elsewhere.canonicalize().unwrap();
    assert!(
        repos["repos"].as_array().unwrap().iter().any(|row| {
            row["root"].as_str() == Some(elsewhere_root.to_string_lossy().as_ref())
                && row["label"].as_str() == Some("Side work")
        }),
        "a recorded repo outside every project folder comes back from discover_repos"
    );
    gateway.shutdown().await.unwrap();
}
