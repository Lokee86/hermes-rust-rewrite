use super::*;
use axum::{Json, Router, response::IntoResponse, routing::post};

async fn start_gateway(dir: &std::path::Path) -> RunningGateway {
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    Gateway::start(GatewayConfig::new(dir, config)).await.unwrap()
}

/// A two-tool MCP server over streamable HTTP, answering without credentials.
async fn fixture_mcp_server() -> String {
    let route = post(|Json(msg): Json<Value>| async move {
        let reply = |result: Value| Json(json!({"jsonrpc":"2.0","id":msg["id"],"result":result})).into_response();
        match msg["method"].as_str().unwrap_or_default() {
            "initialize" => reply(json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}}})),
            "tools/list" => reply(json!({"tools":[
                {"name":"read_file","description":"Read a file","inputSchema":{"type":"object","required":["path"]}},
                {"name":"write_file","description":"Write a file","inputSchema":{"type":"object"}},
            ]})),
            _ => axum::http::StatusCode::ACCEPTED.into_response(),
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, Router::new().route("/mcp", route)).await.unwrap() });
    url
}

#[tokio::test]
async fn empty_profile_shapes() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(dir.path()).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    // The private client sees the MCP kind and the native Telegram kind;
    // nothing is configured yet.
    let catalog = call("connectors.catalog", json!({})).await.unwrap();
    let slugs: Vec<&str> = catalog["connectors"].as_array().unwrap()
        .iter().filter_map(|row| row["slug"].as_str()).collect();
    assert_eq!(slugs, ["mcp", "telegram"], "{catalog}");
    assert_eq!(catalog["connectors"][0]["category"], "mcp");
    assert_eq!(catalog["connectors"][0]["logo_url"], Value::Null);

    let listed = call("connectors.list", json!({})).await.unwrap();
    assert_eq!(listed, json!({"available": true, "connectors": []}));

    let tools = call("connectors.tools", json!({"slug": "mcp"})).await.unwrap_err();
    assert_eq!(tools.code, 4064, "{tools:?}");

    // Engine defaults apply (mcp_tools on, no filter): unrestricted.
    let policy = call("connectors.policy.get", json!({})).await.unwrap();
    assert_eq!(policy["effective"]["mode"], "unrestricted", "{policy}");
    assert_eq!(policy["effective"]["version"], 1);
    assert!(!policy["effective"]["revision"].as_str().unwrap().is_empty());
    assert!(policy["effective"]["issued_at_ms"].as_i64().is_some_and(|at| at > 0));
    assert_eq!(policy["layers"].as_array().unwrap().len(), 1);
    assert_eq!(policy["layers"][0]["kind"], "member");
    assert_eq!(policy["layers"][0]["body"]["mode"], "unrestricted");
    assert_eq!(policy["layers"][0]["revision"], policy["effective"]["revision"]);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn configured_mcp_row_hides_the_token_and_policy_follows_the_filter() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(dir.path()).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    mercury_engine::connector::save(dir.path(), "http://127.0.0.1:1234/mcp", "fixture-token-secret", false).unwrap();
    let listed = call("connectors.list", json!({})).await.unwrap();
    assert!(
        !listed.to_string().contains("fixture-token-secret"),
        "the token must never echo"
    );
    let rows = listed["connectors"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{listed}");
    let row = &rows[0];
    assert_eq!(row["connector"], "mcp");
    assert_eq!(row["enabled"], true);
    assert_eq!(row["connected"], false);
    assert_eq!(row["connection_status"], "configured");
    assert_eq!(row["has_token"], true);
    assert_eq!(row["url"], "http://127.0.0.1:1234/mcp");
    assert_eq!(row["gateway_disabled_tools"], json!([]));

    // An exclude filter is the deny policy the engine applies.
    let url = "http://127.0.0.1:1234/mcp";
    let changes = json!({"mcp_server_settings": {url: {"tools": {"exclude": ["write_file"]}}}});
    ProfileSettings::update(dir.path(), changes.as_object().unwrap()).unwrap();
    let row = &call("connectors.list", json!({})).await.unwrap()["connectors"][0];
    assert_eq!(row["gateway_disabled_tools"], json!(["write_file"]));
    let policy = call("connectors.policy.get", json!({})).await.unwrap();
    assert_eq!(policy["effective"]["mode"], "deny", "{policy}");
    assert_eq!(policy["effective"]["tools"]["mcp"], json!(["write_file"]));
    assert_eq!(policy["effective"]["tags"]["disable"], json!(["write_file"]));
    assert_eq!(policy["layers"][0]["body"]["mode"], "deny");

    // An include filter wins over exclude, as in the engine.
    let changes = json!({"mcp_server_settings": {url: {"tools": {"include": ["read_file"], "exclude": ["read_file"]}}}});
    ProfileSettings::update(dir.path(), changes.as_object().unwrap()).unwrap();
    let policy = call("connectors.policy.get", json!({})).await.unwrap();
    assert_eq!(policy["effective"]["mode"], "allow", "{policy}");
    assert_eq!(policy["effective"]["tools"]["mcp"], json!(["read_file"]));
    assert_eq!(policy["effective"]["connectors"], json!(["mcp"]));

    // The master switch off is deny-all, and a disabled connector exposes
    // no tools without being probed.
    let changes = json!({"mcp_tools": false});
    ProfileSettings::update(dir.path(), changes.as_object().unwrap()).unwrap();
    let policy = call("connectors.policy.get", json!({})).await.unwrap();
    assert_eq!(policy["effective"]["mode"], "deny-all", "{policy}");
    let row = &call("connectors.list", json!({})).await.unwrap()["connectors"][0];
    assert_eq!(row["enabled"], false);
    assert_eq!(row["connection_status"], "disabled");
    let tools = call("connectors.tools", json!({"slug": "mcp"})).await.unwrap();
    assert_eq!(tools["tools"], json!([]));
    assert_eq!(tools["stale"], true);
    assert_eq!(tools["source"], "cache");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn tools_probe_the_configured_mcp_server() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(dir.path()).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    let url = fixture_mcp_server().await;
    mercury_engine::connector::save(dir.path(), &url, "", false).unwrap();
    for params in [json!({"slug": "mcp"}), json!({"slug": "mcp", "refresh": true})] {
        let listed = call("connectors.tools", params).await.unwrap();
        assert_eq!(listed["connector"], "mcp", "{listed}");
        assert_eq!(listed["source"], "network");
        assert_eq!(listed["stale"], false);
        assert!(listed["fetched_at"].as_f64().is_some_and(|at| at > 0.0));
        let tools = listed["tools"].as_array().unwrap();
        let read = tools.iter().find(|tool| tool["name"] == "read_file").expect("read_file listed");
        assert_eq!(read["slug"], "mcp");
        assert_eq!(read["description"], "Read a file");
        assert_eq!(read["facet"], "unclassified");
        assert_eq!(read["no_auth"], true);
        assert_eq!(read["deprecated"], false);
        assert!(tools.iter().any(|tool| tool["name"] == "write_file"));
    }

    let unknown = call("connectors.tools", json!({"slug": "no_such_connector"})).await.unwrap_err();
    assert_eq!(unknown.code, 4064, "{unknown:?}");
    // Telegram is a catalog kind but holds no configuration here.
    let telegram = call("connectors.tools", json!({"slug": "telegram"})).await.unwrap_err();
    assert_eq!(telegram.code, 4064, "{telegram:?}");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn telegram_row_reports_saved_state_without_the_token() {
    let dir = tempfile::tempdir().unwrap();
    let token_text = "123456:abcdefghijklmnopqrstuvwxyz1234567890";
    mercury_telegram::Store::new(dir.path())
        .save_settings(&mercury_telegram::Settings {
            version: 1,
            token: Some(mercury_telegram::Token::parse(token_text).unwrap()),
            allowed: std::collections::BTreeSet::from([42]),
            bot: Some(mercury_telegram::Identity {
                id: 777,
                username: "fixture_bot".into(),
                name: "Fixture Bot".into(),
            }),
            enabled: false,
            agent_replies: true,
            cpa_operators: Default::default(),
        })
        .unwrap();

    let gateway = start_gateway(dir.path()).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let listed = shared.dispatch("connectors.list", &json!({}), &local).await.unwrap();
    assert!(
        !listed.to_string().contains(token_text),
        "the bot token must never echo"
    );
    let rows = listed["connectors"].as_array().unwrap();
    let row = rows.iter().find(|row| row["connector"] == "telegram").expect("telegram row");
    assert_eq!(row["enabled"], false);
    assert_eq!(row["connected"], false);
    assert_eq!(row["connection_status"], "inactive");
    assert_eq!(row["has_token"], true);
    assert_eq!(row["agent_replies"], true);
    assert_eq!(row["bot"]["id"], 777);
    assert_eq!(row["bot"]["username"], "fixture_bot");

    // A configured chat connector exposes no tools.
    let tools = shared
        .dispatch("connectors.tools", &json!({"slug": "telegram"}), &local)
        .await
        .unwrap();
    assert_eq!(tools["connector"], "telegram");
    assert_eq!(tools["tools"], json!([]));
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn malformed_params_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(dir.path()).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    for (method, params) in [
        ("connectors.catalog", json!({"bogus": 1})),
        ("connectors.catalog", json!({"profile": 42})),
        ("connectors.list", json!({"owner": {"type": "session", "session_id": "s"}})),
        ("connectors.list", json!({"owner": "account"})),
        ("connectors.list", json!({"owner": {"type": "account", "extra": 1}})),
        ("connectors.list", json!({"profile": 42})),
        ("connectors.tools", json!({})),
        ("connectors.tools", json!({"slug": ""})),
        ("connectors.tools", json!({"slug": 42})),
        ("connectors.tools", json!({"slug": "mcp", "refresh": "yes"})),
        ("connectors.tools", json!({"slug": "mcp", "bogus": 1})),
        ("connectors.policy.get", json!({"bogus": 1})),
        ("connectors.policy.get", json!("nope")),
    ] {
        let refused = call(method, params.clone()).await.unwrap_err();
        assert_eq!(refused.code, -32602, "{method} {params}: {refused:?}");
    }
    // The account owner shape is the one profile-scope owner accepted
    // (it then reads as the empty profile).
    let listed = call("connectors.list", json!({"owner": {"type": "account"}})).await.unwrap();
    assert_eq!(listed["connectors"], json!([]));
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn granted_member_is_denied_connector_reads() {
    use reliquary_governance::{
        Assignment, HostAction, MemberId, MembershipSource, Permission, PolicyChange, PolicyMutation,
        RequestId, RoleDefinition, RoleId,
    };
    let home = tempfile::tempdir().unwrap();
    fs::write(home.path().join("agent-settings.json"), r#"{"memory_provider":"off"}"#).unwrap();
    let mut config = GatewayConfig::new(
        home.path(),
        Config {
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "fixture".into(),
            api_key: "fixture".into(),
            ..Default::default()
        },
    );
    config.teams_plugin = Some(stock_plugins::TEST_TEAMS);
    let gateway = Gateway::start(config).await.unwrap();
    let shared = &gateway.shared;
    let identity = auth::mercury::VerifiedIdentity {
        issuer: "https://accounts.google.com".into(),
        subject: "connector-member-fixture".into(),
    };
    let catalog = shared
        .auth
        .teams
        .initialize(
            &identity.issuer,
            reliquary_governance::VerifiedIdentity::from_verified_claims(&identity.issuer, "owner-fixture"),
        )
        .unwrap();
    let owner = catalog.trusted_recovery_actor().unwrap();
    let scope = teams::general_scope(catalog.profile());
    let assignment = Assignment { member: MemberId::new(), role: RoleId::new(), scope };
    catalog
        .apply(
            &owner,
            &PolicyMutation {
                request_id: RequestId::new(),
                expected_revision: catalog.revision().unwrap(),
                changes: vec![
                    PolicyChange::AddMember {
                        member: assignment.member,
                        source: MembershipSource::Teams,
                        identity: identity.policy_binding(),
                    },
                    PolicyChange::CreateRole {
                        role: assignment.role,
                        definition: RoleDefinition {
                            name: "Connectors".into(),
                            tier: 0,
                            permissions: [
                                Permission::Access,
                                Permission::Host(HostAction::new("mercury.view_connector_state").unwrap()),
                            ].into(),
                            scopes: [scope].into(),
                        },
                    },
                    PolicyChange::AssignRole(assignment),
                    PolicyChange::SetTeamsEnabled(true),
                ],
            },
        )
        .unwrap();
    let actor = shared.auth.teams.admit(&identity.policy_binding()).unwrap();
    let member = Peer {
        id: new_id(),
        events: Arc::default(),
        stop: CancellationToken::new(),
        canonical: true,
        local_native: false,
        provider_admin: false,
        verified_identity: Some(auth::mercury::VerifiedLogin::fixture(identity)),
        member: Some(actor),
        principal: None,
        allow_unattached: false,
    };
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &member).await;

    // Connector reads stay off member_profile_read (like
    // mcp.servers.list/status): even with the view_connector_state grant
    // a member neither discovers nor calls them, configured or not. The
    // policy write is refused the same way.
    mercury_engine::connector::save(home.path(), "http://127.0.0.1:1234/mcp", "", false).unwrap();
    let discovered = call("rpc.discover", json!({})).await.unwrap();
    let methods = discovered["methods"].as_array().unwrap();
    for method in ["connectors.catalog", "connectors.list", "connectors.tools", "connectors.policy.get", "connectors.policy.set"] {
        assert!(
            !methods.iter().any(|listed| listed == method),
            "{method} must stay undiscovered for members: {discovered}"
        );
        let params = if method == "connectors.tools" { json!({"slug": "mcp"}) } else { json!({}) };
        let refused = call(method, params).await.unwrap_err();
        assert_eq!(refused.code, 4403, "{method}: {refused:?}");
    }
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn policy_get_reports_scope_stored_and_distinct_revisions() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(dir.path()).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
    let settings_file = dir.path().join("agent-settings.json");
    let _ = fs::remove_file(&settings_file);

    // No settings file: the engine defaults read as the effective policy,
    // with stored saying none stood behind the read.
    let policy = call("connectors.policy.get", json!({})).await.unwrap();
    assert_eq!(policy["effective"]["mode"], "unrestricted", "{policy}");
    assert_eq!(policy["effective"]["applies_to"], "profile_mcp", "{policy}");
    assert_eq!(policy["layers"][0]["body"]["applies_to"], "profile_mcp", "{policy}");
    assert_eq!(policy["effective"]["stored"], false, "{policy}");
    assert_eq!(policy["layers"][0]["body"]["stored"], false, "{policy}");
    let defaults_revision = policy["effective"]["revision"].as_str().unwrap().to_owned();

    // An explicit defaults file is stored, with the same effective revision.
    fs::write(&settings_file, "{}").unwrap();
    let policy = call("connectors.policy.get", json!({})).await.unwrap();
    assert_eq!(policy["effective"]["stored"], true, "{policy}");
    assert_eq!(policy["effective"]["revision"], defaults_revision, "{policy}");

    let url = "http://127.0.0.1:1234/mcp";
    mercury_engine::connector::save(dir.path(), url, "", false).unwrap();
    let revision_of = |policy: &Value| policy["effective"]["revision"].as_str().unwrap().to_owned();

    // An explicit empty include keeps nothing in the engine: it reports
    // allow-nothing, never an allow with an empty tool list.
    let changes = json!({"mcp_server_settings": {url: {"tools": {"include": []}}}});
    ProfileSettings::update(dir.path(), changes.as_object().unwrap()).unwrap();
    let policy = call("connectors.policy.get", json!({})).await.unwrap();
    assert_eq!(policy["effective"]["mode"], "allow-nothing", "{policy}");
    assert_eq!(policy["effective"]["tools"]["mcp"], json!([]), "{policy}");
    let empty_include_revision = revision_of(&policy);
    assert_ne!(empty_include_revision, defaults_revision, "{policy}");

    // A non-empty include is the plain allow, at its own revision.
    let changes = json!({"mcp_server_settings": {url: {"tools": {"include": ["read_file"]}}}});
    ProfileSettings::update(dir.path(), changes.as_object().unwrap()).unwrap();
    let policy = call("connectors.policy.get", json!({})).await.unwrap();
    assert_eq!(policy["effective"]["mode"], "allow", "{policy}");
    let allow_revision = revision_of(&policy);
    assert_ne!(allow_revision, empty_include_revision, "{policy}");

    // The engine ignores exclude under an include, but the revision still
    // covers it: adding one changes the revision, not the mode.
    let changes = json!({"mcp_server_settings": {url: {"tools": {"include": ["read_file"], "exclude": ["write_file"]}}}});
    ProfileSettings::update(dir.path(), changes.as_object().unwrap()).unwrap();
    let policy = call("connectors.policy.get", json!({})).await.unwrap();
    assert_eq!(policy["effective"]["mode"], "allow", "{policy}");
    assert_ne!(revision_of(&policy), allow_revision, "{policy}");

    // Both deny-all causes render one mode with distinct revisions.
    ProfileSettings::update(dir.path(), json!({"mcp_tools": false}).as_object().unwrap()).unwrap();
    let policy = call("connectors.policy.get", json!({})).await.unwrap();
    assert_eq!(policy["effective"]["mode"], "deny-all", "{policy}");
    let master_off_revision = revision_of(&policy);
    let changes = json!({"mcp_tools": true, "external_memory_connector": true});
    ProfileSettings::update(dir.path(), changes.as_object().unwrap()).unwrap();
    let policy = call("connectors.policy.get", json!({})).await.unwrap();
    assert_eq!(policy["effective"]["mode"], "deny-all", "{policy}");
    assert_ne!(revision_of(&policy), master_off_revision, "{policy}");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn tools_etag_distinguishes_filter_and_credential_shapes() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(dir.path()).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    let url = fixture_mcp_server().await;
    mercury_engine::connector::save(dir.path(), &url, "", false).unwrap();
    let listed = call("connectors.list", json!({})).await.unwrap();
    let url = listed["connectors"][0]["url"].as_str().unwrap().to_owned();
    let etag = |tools: &Value| tools["etag"].as_str().unwrap().to_owned();
    let set_filter = |tools: Value| {
        let changes = json!({"mcp_server_settings": {url.as_str(): {"tools": tools}}});
        ProfileSettings::update(dir.path(), changes.as_object().unwrap()).unwrap();
    };

    // Disabled, the endpoint answers from cache with its etag. An absent
    // include and an explicit empty include must not share one.
    ProfileSettings::update(dir.path(), json!({"mcp_tools": false}).as_object().unwrap()).unwrap();
    let no_filter = etag(&call("connectors.tools", json!({"slug": "mcp"})).await.unwrap());
    set_filter(json!({"include": []}));
    let empty_include = etag(&call("connectors.tools", json!({"slug": "mcp"})).await.unwrap());
    assert_ne!(empty_include, no_filter);

    // Length-prefixed entries: one comma-bearing name differs from two names.
    set_filter(json!({"include": ["a,b"]}));
    let comma_one = etag(&call("connectors.tools", json!({"slug": "mcp"})).await.unwrap());
    set_filter(json!({"include": ["a", "b"]}));
    let comma_two = etag(&call("connectors.tools", json!({"slug": "mcp"})).await.unwrap());
    assert_ne!(comma_two, comma_one);

    // Credential presence is in the seed (its value never is).
    mercury_engine::connector::save(dir.path(), &url, "fixture-token", false).unwrap();
    let with_token = etag(&call("connectors.tools", json!({"slug": "mcp"})).await.unwrap());
    assert_ne!(with_token, comma_two);
    mercury_engine::connector::save(dir.path(), &url, "", false).unwrap();

    // Enabled state is in the seed too.
    ProfileSettings::update(dir.path(), json!({"mcp_tools": true}).as_object().unwrap()).unwrap();
    let enabled = etag(&call("connectors.tools", json!({"slug": "mcp"})).await.unwrap());
    assert_ne!(enabled, comma_two);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn tools_mcp_slug_refuses_non_private_peers_uniformly() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(dir.path()).await;
    let shared = &gateway.shared;
    let remote = peer(false);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &remote).await;

    // Unconfigured, configured-and-enabled, and configured-and-disabled
    // all read the same refusal to a non-private peer.
    let refused = call("connectors.tools", json!({"slug": "mcp"})).await.unwrap_err();
    assert_eq!(refused.code, 4403, "{refused:?}");
    mercury_engine::connector::save(dir.path(), "http://127.0.0.1:1234/mcp", "", false).unwrap();
    let refused = call("connectors.tools", json!({"slug": "mcp"})).await.unwrap_err();
    assert_eq!(refused.code, 4403, "{refused:?}");
    ProfileSettings::update(dir.path(), json!({"mcp_tools": false}).as_object().unwrap()).unwrap();
    let refused = call("connectors.tools", json!({"slug": "mcp"})).await.unwrap_err();
    assert_eq!(refused.code, 4403, "{refused:?}");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn plugin_server_named_mcp_does_not_shadow_the_profile_endpoint_row() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("plugins")).unwrap();
    fs::write(
        dir.path().join("plugins").join("installed.json"),
        json!([{
            "name": "fixture-plugin", "title": "Fixture", "version": "1",
            "description": "", "sha": "", "enabled": true,
            "servers": ["mcp"], "skills": [],
        }])
        .to_string(),
    )
    .unwrap();

    let gateway = start_gateway(dir.path()).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    let unconfigured = call("connectors.list", json!({})).await.unwrap();
    assert!(unconfigured["connectors"].as_array().unwrap().is_empty(), "{unconfigured}");
    let unknown = call("connectors.tools", json!({"slug":"mcp"})).await.unwrap_err();
    assert_eq!(unknown.code, 4064);

    mercury_engine::connector::save(dir.path(), "http://127.0.0.1:1234/mcp", "", false).unwrap();

    // The canonical endpoint row wins the slug; the plugin server named
    // mcp adds neither a second list row nor a second catalog row.
    let listed = call("connectors.list", json!({})).await.unwrap();
    let mcp_rows: Vec<&Value> = listed["connectors"].as_array().unwrap()
        .iter().filter(|row| row["connector"] == "mcp").collect();
    assert_eq!(mcp_rows.len(), 1, "{listed}");
    assert_eq!(mcp_rows[0]["url"], "http://127.0.0.1:1234/mcp", "{listed}");
    assert_eq!(mcp_rows[0]["source"], "profile", "{listed}");

    let catalog = call("connectors.catalog", json!({})).await.unwrap();
    let slugs: Vec<&str> = catalog["connectors"].as_array().unwrap()
        .iter().filter_map(|row| row["slug"].as_str()).collect();
    assert_eq!(slugs, ["mcp", "telegram"], "{catalog}");
    gateway.shutdown().await.unwrap();
}

struct RelayFactory;

impl crate::messaging::AdapterFactory for RelayFactory {
    fn descriptor(&self) -> crate::messaging::Descriptor {
        crate::messaging::Descriptor {
            platform: "relaychat".into(),
            version: crate::messaging::CONTRACT_VERSION,
            capabilities: crate::messaging::Capabilities::TEXT,
        }
    }

    fn connect(
        &self,
        _cancel: CancellationToken,
    ) -> crate::messaging::AdapterFuture<'_, Result<crate::messaging::VerifiedAdapter, crate::messaging::ConnectionFailure>> {
        Box::pin(async { Err(crate::messaging::ConnectionFailure::Configuration) })
    }
}

#[tokio::test]
async fn named_messaging_connection_slug_resolves_in_tools() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = GatewayConfig::new(
        dir.path(),
        Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() },
    );
    config.adapters = vec![crate::messaging::AdapterConfig {
        name: "myrelay".into(),
        factory: Arc::new(RelayFactory),
        policy: Default::default(),
    }];
    let gateway = Gateway::start(config).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    // The catalog lists the connection name tools resolves, not its platform.
    let catalog = call("connectors.catalog", json!({})).await.unwrap();
    let slugs: Vec<&str> = catalog["connectors"].as_array().unwrap()
        .iter().filter_map(|row| row["slug"].as_str()).collect();
    assert!(slugs.contains(&"myrelay"), "{catalog}");
    assert!(!slugs.contains(&"relaychat"), "{catalog}");

    let tools = call("connectors.tools", json!({"slug": "myrelay"})).await.unwrap();
    assert_eq!(tools["connector"], "myrelay", "{tools}");
    assert_eq!(tools["tools"], json!([]), "{tools}");

    let listed = call("connectors.list", json!({})).await.unwrap();
    assert!(
        listed["connectors"].as_array().unwrap()
            .iter().any(|row| row["connector"] == "myrelay" && row["platform"] == "relaychat"),
        "{listed}"
    );
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn policy_set_round_trips_through_policy_get() {
    let dir = tempfile::tempdir().unwrap();
    let url = "http://127.0.0.1:1234/mcp";
    mercury_engine::connector::save(dir.path(), url, "fixture-token-secret", false).unwrap();
    let gateway = start_gateway(dir.path()).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
    let revision_of = |policy: &Value| policy["effective"]["revision"].as_str().unwrap().to_owned();

    let before = call("connectors.policy.get", json!({})).await.unwrap();
    assert_eq!(before["effective"]["mode"], "unrestricted", "{before}");
    let revision = revision_of(&before);

    // Disabling the connector is the deny-all the get then reports.
    let set = call(
        "connectors.policy.set",
        json!({"expected_revision": revision, "change": {"type": "connector", "connector": "mcp", "enabled": false}}),
    )
    .await
    .unwrap();
    assert_eq!(set["effective"]["mode"], "deny-all", "{set}");
    assert_ne!(set["revision"].as_str().unwrap(), revision);
    assert_eq!(set["revision"], set["effective"]["revision"], "{set}");
    let after = call("connectors.policy.get", json!({})).await.unwrap();
    assert_eq!(after["effective"]["mode"], set["effective"]["mode"], "{after}");
    assert_eq!(after["effective"]["revision"], set["revision"], "{after}");
    assert_eq!(ProfileSettings::load(dir.path()).unwrap().mcp_tools, false);

    // Re-enabling restores the unrestricted effective policy.
    let set = call(
        "connectors.policy.set",
        json!({"expected_revision": after["effective"]["revision"], "change": {"type": "connector", "connector": "mcp", "enabled": true}}),
    )
    .await
    .unwrap();
    assert_eq!(set["effective"]["mode"], "unrestricted", "{set}");
    assert_eq!(ProfileSettings::load(dir.path()).unwrap().mcp_tools, true);

    // A tools change persists the disabled list as the endpoint exclude
    // filter, and the get reports it as the deny policy.
    let set = call(
        "connectors.policy.set",
        json!({"expected_revision": set["revision"], "change": {"type": "tools", "connector": "mcp", "disabled_tools": ["write_file"]}}),
    )
    .await
    .unwrap();
    assert_eq!(set["effective"]["mode"], "deny", "{set}");
    assert_eq!(set["effective"]["tools"]["mcp"], json!(["write_file"]));
    assert_eq!(set["effective"]["tags"]["disable"], json!(["write_file"]));
    let stored = ProfileSettings::load(dir.path()).unwrap();
    assert_eq!(stored.mcp_server_settings[url].tools.exclude, ["write_file"]);
    assert_eq!(stored.mcp_server_settings[url].tools.include, None);
    let after = call("connectors.policy.get", json!({})).await.unwrap();
    assert_eq!(after["effective"]["mode"], set["effective"]["mode"], "{after}");
    assert_eq!(after["effective"]["revision"], set["revision"], "{after}");
    assert_eq!(after["layers"][0]["body"]["mode"], "deny", "{after}");
    // The disabled list engine-side blocks the named tool only.
    assert!(!stored.mcp_server_settings[url].tools.allows("write_file"));
    assert!(stored.mcp_server_settings[url].tools.allows("read_file"));

    // Clearing the list restores unrestricted, and none of the writes
    // touched the saved endpoint credential.
    let cleared = call(
        "connectors.policy.set",
        json!({"expected_revision": set["revision"], "change": {"type": "tools", "connector": "mcp", "disabled_tools": []}}),
    )
    .await
    .unwrap();
    assert_eq!(cleared["effective"]["mode"], "unrestricted", "{cleared}");
    let listed = call("connectors.list", json!({})).await.unwrap();
    assert_eq!(listed["connectors"][0]["has_token"], true, "{listed}");
    assert!(!listed.to_string().contains("fixture-token-secret"));
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn policy_set_refuses_stale_revisions_and_bad_shapes() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(dir.path()).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    let policy = call("connectors.policy.get", json!({})).await.unwrap();
    let revision = policy["effective"]["revision"].as_str().unwrap().to_owned();
    let disable = json!({"type": "connector", "connector": "mcp", "enabled": false});

    // A stale (or foreign-shaped) expectation conflicts and writes nothing.
    for stale in ["stale-revision", "01ARZ3NDEKTSV4RRFFQ69G5FAV"] {
        let refused = call(
            "connectors.policy.set",
            json!({"expected_revision": stale, "change": disable}),
        )
        .await
        .unwrap_err();
        assert_eq!(refused.code, 4409, "{stale}: {refused:?}");
        assert_eq!(refused.data["reason"], "policy_conflict", "{refused:?}");
    }
    assert_eq!(ProfileSettings::load(dir.path()).unwrap().mcp_tools, true);

    // After one successful write the pre-write revision is stale.
    let set = call(
        "connectors.policy.set",
        json!({"expected_revision": revision, "change": disable}),
    )
    .await
    .unwrap();
    assert_eq!(set["effective"]["mode"], "deny-all", "{set}");
    let refused = call(
        "connectors.policy.set",
        json!({"expected_revision": revision, "change": {"type": "connector", "connector": "mcp", "enabled": true}}),
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code, 4409, "{refused:?}");
    assert_eq!(ProfileSettings::load(dir.path()).unwrap().mcp_tools, false);

    // Malformed shapes are params errors.
    for params in [
        json!({}),
        json!({"expected_revision": revision}),
        json!({"change": disable}),
        json!({"expected_revision": "", "change": disable}),
        json!({"expected_revision": 42, "change": disable}),
        json!({"expected_revision": set["revision"], "bogus": 1, "change": disable}),
        json!({"expected_revision": set["revision"], "change": "nope"}),
        json!({"expected_revision": set["revision"], "change": {"type": "bogus"}}),
        json!({"expected_revision": set["revision"], "change": {"type": "connector", "connector": "telegram", "enabled": true}}),
        json!({"expected_revision": set["revision"], "change": {"type": "connector", "connector": "mcp"}}),
        json!({"expected_revision": set["revision"], "change": {"type": "connector", "connector": "mcp", "enabled": "yes"}}),
        json!({"expected_revision": set["revision"], "change": {"type": "connector", "connector": "mcp", "enabled": true, "extra": 1}}),
        json!({"expected_revision": set["revision"], "change": {"type": "tools", "connector": "mcp"}}),
        json!({"expected_revision": set["revision"], "change": {"type": "tools", "connector": "mcp", "disabled_tools": "write_file"}}),
        json!({"expected_revision": set["revision"], "change": {"type": "tools", "connector": "mcp", "disabled_tools": [42]}}),
        json!({"expected_revision": set["revision"], "change": {"type": "tools", "connector": "mcp", "disabled_tools": [""]}}),
        json!({"expected_revision": set["revision"], "change": {"type": "tools", "connector": "mcp", "disabled_tools": ["x".repeat(129)]}}),
        json!({"expected_revision": set["revision"], "change": {"type": "tools", "connector": "no_such", "disabled_tools": []}}),
    ] {
        let refused = call("connectors.policy.set", params.clone()).await.unwrap_err();
        assert_eq!(refused.code, -32602, "{params}: {refused:?}");
    }

    // A tools change needs a configured endpoint to key the filter by.
    // (This profile saved none; the connector enable above needed none.)
    let refused = call(
        "connectors.policy.set",
        json!({"expected_revision": set["revision"], "change": {"type": "tools", "connector": "mcp", "disabled_tools": ["write_file"]}}),
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code, -32602, "{refused:?}");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn policy_set_is_owner_only_for_remote_peers() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(dir.path()).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let policy = shared.dispatch("connectors.policy.get", &json!({}), &local).await.unwrap();
    let params = json!({
        "expected_revision": policy["effective"]["revision"],
        "change": {"type": "connector", "connector": "mcp", "enabled": false},
    });
    // A canonical non-local peer is refused at the PRIVATE gate, before
    // the handler can read or write anything.
    let remote = peer(false);
    let refused = shared.dispatch("connectors.policy.set", &params, &remote).await.unwrap_err();
    assert_eq!(refused.code, 4403, "{refused:?}");
    assert_eq!(ProfileSettings::load(dir.path()).unwrap().mcp_tools, true);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn policy_set_tools_refuses_while_an_allowlist_stands() {
    let dir = tempfile::tempdir().unwrap();
    let url = "http://127.0.0.1:1234/mcp";
    mercury_engine::connector::save(dir.path(), url, "fixture-token-secret", false).unwrap();
    // Include-mode fixture: the endpoint filter is an allowlist.
    let changes = json!({"mcp_server_settings": {url: {"tools": {"include": ["read_file"], "exclude": ["read_file"]}}}});
    ProfileSettings::update(dir.path(), changes.as_object().unwrap()).unwrap();
    let gateway = start_gateway(dir.path()).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    let policy = call("connectors.policy.get", json!({})).await.unwrap();
    assert_eq!(policy["effective"]["mode"], "allow", "{policy}");
    let revision = policy["effective"]["revision"].as_str().unwrap().to_owned();

    // A tools change would clear the allowlist and flip allow to deny;
    // it is refused and nothing is written.
    let refused = call(
        "connectors.policy.set",
        json!({"expected_revision": revision, "change": {"type": "tools", "connector": "mcp", "disabled_tools": ["write_file"]}}),
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code, 4409, "{refused:?}");
    assert_eq!(refused.data["reason"], "policy_conflict", "{refused:?}");
    assert!(refused.message.contains("allowlist"), "{refused:?}");
    let stored = ProfileSettings::load(dir.path()).unwrap();
    assert_eq!(stored.mcp_server_settings[url].tools.include, Some(vec!["read_file".to_owned()]));
    assert_eq!(stored.mcp_server_settings[url].tools.exclude, ["read_file"]);
    let after = call("connectors.policy.get", json!({})).await.unwrap();
    assert_eq!(after["effective"]["mode"], "allow", "{after}");
    assert_eq!(after["effective"]["revision"], revision, "{after}");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn plugin_http_discovery_probes_only_the_enabled_connector_for_the_owner() {
    use mercury_engine::plugins::{CatalogEntry, Installed, PluginProvenance, PluginSource};

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let url = fixture_mcp_server().await;
    let mut records = Vec::new();
    for (name, enabled) in [("available", true), ("paused", false)] {
        let checkout = root.join("plugins").join(name);
        fs::create_dir_all(&checkout).unwrap();
        fs::write(checkout.join("plugin.json"), json!({"name": name}).to_string()).unwrap();
        fs::write(checkout.join("mcp.json"), json!({
            "mcpServers": { (name): { "type": "streamable-http", "url": &url } }
        }).to_string()).unwrap();
        let source = PluginSource::from_catalog(&CatalogEntry {
            repo: format!("https://example.test/fixtures/{name}"),
            sha: "f".repeat(40),
            ..Default::default()
        }).unwrap();
        records.push(Installed {
            name: name.into(),
            enabled,
            servers: vec![name.into()],
            sha: source.commit.clone(),
            provenance: Some(PluginProvenance::capture(source, &checkout, &[], None).unwrap()),
            ..Default::default()
        });
    }
    fs::write(root.join("plugins/installed.json"), serde_json::to_vec(&records).unwrap()).unwrap();
    let gateway = start_gateway(root).await;
    let local = peer(true);
    let remote = peer(false);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;

    let listed = call("connectors.list", json!({})).await.unwrap();
    let rows = listed["connectors"].as_array().unwrap();
    assert!(rows.iter().any(|row| row["connector"] == "available" && row["tool_discovery"] == "live"));
    assert!(rows.iter().any(|row| row["connector"] == "paused" && row["tool_discovery"] == "unavailable"));
    assert!(rows.iter().all(|row| row["policy_controls"] == json!([])));
    let live = call("connectors.tools", json!({"slug": "available"})).await.unwrap();
    assert_eq!(live["tool_discovery"], "live");
    assert!(live["tools"].as_array().unwrap().iter().any(|tool| tool["name"] == "read_file"));
    let paused = call("connectors.tools", json!({"slug": "paused", "refresh": true})).await.unwrap();
    assert_eq!(paused["tool_discovery"], "unavailable");
    assert_eq!(paused["tools"], json!([]));
    let refused = gateway.shared.dispatch("connectors.tools", &json!({"slug": "available"}), &remote).await.unwrap_err();
    assert_eq!(refused.code, 4403);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn policy_revision_refuses_a_replaced_default_connector() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    mercury_engine::connector::save(root, "http://127.0.0.1:1234/mcp", "", false).unwrap();
    let gateway = start_gateway(root).await;
    let local = peer(true);
    let snapshot = gateway.shared.dispatch("connectors.policy.get", &json!({}), &local).await.unwrap();
    mercury_engine::connector::save(root, "http://127.0.0.1:1235/mcp", "", false).unwrap();
    let error = gateway.shared.dispatch("connectors.policy.set", &json!({
        "expected_revision": snapshot["effective"]["revision"],
        "change": {"type":"tools", "connector":"mcp", "disabled_tools":["read_file"]}
    }), &local).await.unwrap_err();
    assert_eq!(error.code, 4409);
    assert!(ProfileSettings::load(root).unwrap().mcp_server_settings.is_empty());
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn per_profile_tool_switch_keeps_the_same_connected_account_enabled_elsewhere() {
    let url = fixture_mcp_server().await;
    let profile_a = tempfile::tempdir().unwrap();
    let profile_b = tempfile::tempdir().unwrap();
    for profile in [&profile_a, &profile_b] {
        mercury_engine::connector::save(profile.path(), &url, "shared-account-token", false).unwrap();
    }
    let gateway_a = start_gateway(profile_a.path()).await;
    let gateway_b = start_gateway(profile_b.path()).await;
    let local = peer(true);
    let call_a = async |method: &str, params: Value| gateway_a.shared.dispatch(method, &params, &local).await;
    let call_b = async |method: &str, params: Value| gateway_b.shared.dispatch(method, &params, &local).await;
    let names = |tools: &Value| -> Vec<String> {
        tools["tools"].as_array().unwrap().iter()
            .filter_map(|tool| tool["name"].as_str().map(str::to_owned)).collect()
    };

    let policy_a = call_a("connectors.policy.get", json!({})).await.unwrap();
    let policy_b = call_b("connectors.policy.get", json!({})).await.unwrap();
    let disabled = call_a("connectors.policy.set", json!({
        "expected_revision": policy_a["effective"]["revision"],
        "change": {"type": "tools", "connector": "mcp", "disabled_tools": ["write_file"]},
    })).await.unwrap();
    assert_eq!(disabled["effective"]["tools"]["mcp"], json!(["write_file"]));
    assert_eq!(names(&call_a("connectors.tools", json!({"slug": "mcp"})).await.unwrap()), ["read_file"]);
    assert_eq!(names(&call_b("connectors.tools", json!({"slug": "mcp"})).await.unwrap()), ["read_file", "write_file"]);
    let after_b = call_b("connectors.policy.get", json!({})).await.unwrap();
    assert_eq!(after_b["effective"]["mode"], "unrestricted");
    assert_eq!(after_b["effective"]["revision"], policy_b["effective"]["revision"]);
    let row_a = &call_a("connectors.list", json!({})).await.unwrap()["connectors"][0];
    let row_b = &call_b("connectors.list", json!({})).await.unwrap()["connectors"][0];
    assert_eq!(row_a["gateway_disabled_tools"], json!(["write_file"]));
    assert_eq!(row_b["gateway_disabled_tools"], json!([]));
    assert_eq!(row_a["has_token"], true);
    assert_eq!(row_b["has_token"], true);
    gateway_a.shutdown().await.unwrap();
    gateway_b.shutdown().await.unwrap();
}
