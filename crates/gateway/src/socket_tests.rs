use super::{Config, Gateway, GatewayConfig, PROTOCOL, TICKET_PREFIX};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{fs, time::Duration};
use tokio::time::{Instant, sleep, timeout};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message, client::IntoClientRequest, http::HeaderValue},
};

/// Establish the same live scope a turn supplies when a fixture injects a
/// pending request directly instead of starting a provider.
pub(super) fn prompt_identity(shared: &super::Shared, session: &super::LiveSession) -> super::EffectIdentity {
    let sid = super::lock(&session.summary).id.clone();
    let settings = super::lock(&session.settings);
    let mut view = super::lock(&session.view);
    view.running = true;
    super::EffectIdentity {
        profile: shared.profile_id.clone(),
        session: sid,
        workspace: settings.cwd.as_ref().map(|path| path.to_string_lossy().into_owned()),
        actor: super::EffectActor::operator(None),
        execution_generation: view.generation,
        route_generation: Some(view.authority.route.generation),
    }
}

#[tokio::test]
async fn background_plan_allowance_notice_belongs_to_the_session_not_a_later_turn() {
    use super::client::{ClientMessage, ClientOptions, GatewayClient};
    use mercury_engine::accounts::plan_allowance::TurnLimit;

    let profile = tempfile::tempdir().unwrap();
    let gateway = Gateway::start(GatewayConfig::new(profile.path(), Config::default())).await.unwrap();
    let client = GatewayClient::new(ClientOptions::default());
    let mut events = client.subscribe();
    let ticket = gateway.shared.issue_ticket().unwrap();
    client.connect_local_grant(&gateway.http_url(), &ticket).await.unwrap();
    let created = client.request("session.create", json!({"title":"Background quota"})).await.unwrap();
    let sid = created["session_id"].as_str().unwrap();
    client.request("session.resume", json!({"session_id":sid})).await.unwrap();
    let session = gateway.shared.session(sid).await.unwrap();
    assert!(gateway.shared.background_plan_limit(&session, true, false).is_none());
    assert!(gateway.shared.background_plan_limit(&session, false, true).is_none());
    let notify = gateway.shared.background_plan_limit(&session, false, false).unwrap();
    let prior = super::lock(&session.view).current_admission.replace("later-turn".into());
    notify(TurnLimit::new("background-sign-in"));
    super::lock(&session.view).current_admission = prior;
    let event = timeout(Duration::from_secs(5), async {
        loop {
            if let ClientMessage::Event(event) = events.recv().await.unwrap()
                && event["type"] == "session.plan_limit"
            {
                return event;
            }
        }
    }).await.unwrap();
    assert_eq!(event["session_id"], sid);
    assert!(event.get("admission_id").is_none());
    assert!(!event.to_string().contains("background-sign-in"));
    let limit: TurnLimit = serde_json::from_value(event["payload"].clone()).unwrap();
    assert!(limit.matches("background-sign-in") && !limit.matches("other-account"));
    client.close();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_scoped_controller_cannot_settle_an_operators_tool_approval() {
    use super::client::{ClientOptions, GatewayClient};
    use super::permissions::{SessionGrant, SessionOperation};
    use super::{Approval, ApprovalAction, EffectActor};

    let profile = tempfile::tempdir().unwrap();
    let gateway = Gateway::start(GatewayConfig::new(profile.path(), Config::from_env()))
        .await
        .unwrap();
    let native = GatewayClient::new(ClientOptions::default());
    let ticket = gateway.shared.issue_ticket().unwrap();
    native
        .connect_local_grant(&gateway.http_url(), &ticket)
        .await
        .unwrap();
    let created = native
        .request("session.create", json!({"title":"Owned approval"}))
        .await
        .unwrap();
    let sid = created["session_id"].as_str().unwrap().to_owned();
    native
        .request("session.resume", json!({"session_id":sid}))
        .await
        .unwrap();

    let (answer, decided) = async_channel::bounded(1);
    let session = gateway.shared.session(&sid).await.unwrap();
    let identity = prompt_identity(&gateway.shared, &session);
    {
        let mut view = super::lock(&session.view);
        view.approvals.insert("tool-once".into(), Approval {
            payload: json!({"prompt_id":"tool-once","choices":["once","deny"]}),
            action: ApprovalAction::Tool(answer),
            tool: Some("get_current_time".into()),
            expires_ms: i64::MAX,
            timeout: tokio_util::sync::CancellationToken::new(),
            identity: Some(identity.clone()),
        });
    }

    // A scoped controller holds Control on this session but did not ask for the tool.
    let grant = SessionGrant {
        actor: "delegated-worker".into(),
        sessions: [sid.clone()].into(),
        operations: [
            SessionOperation::Read,
            SessionOperation::Submit,
            SessionOperation::Control,
        ]
        .into(),
    };
    let scoped_ticket = gateway.shared.issue_scoped_ticket(grant.clone()).unwrap();
    let scoped = GatewayClient::new(ClientOptions::default());
    scoped
        .connect_scoped_grant(&gateway.http_url(), &scoped_ticket)
        .await
        .unwrap();
    let refused = scoped
        .request(
            "approval.respond",
            json!({"session_id":sid,"prompt_id":"tool-once","execution_generation":0,"choice":"once"}),
        )
        .await
        .unwrap_err();
    assert_eq!(refused.reason(), Some("approval_owned_by_another_actor"));
    assert!(
        decided.try_recv().is_err(),
        "a refused settle must not execute the tool"
    );
    scoped.close();

    // A grant that no longer names the current route and a read-only ticket
    // are both refused at the transport gate before any tool decision.
    let stale = super::Principal::scoped_at_route(gateway.shared.profile_id.clone(), grant.clone(), 999);
    let readonly = SessionGrant { operations: [SessionOperation::Read].into(), ..grant };
    for (ticket, reason) in [
        (gateway.shared.tickets.issue_scoped(stale).unwrap(), "stale_route"),
        (gateway.shared.issue_scoped_ticket(readonly).unwrap(), "permission_denied"),
    ] {
        let peer = GatewayClient::new(ClientOptions::default());
        peer.connect_scoped_grant(&gateway.http_url(), &ticket).await.unwrap();
        let refused = peer.request("approval.respond", json!({
            "session_id":sid, "prompt_id":"tool-once", "execution_generation":0, "choice":"once",
        })).await.unwrap_err();
        assert_eq!(refused.reason(), Some(reason));
        assert!(decided.try_recv().is_err());
        peer.close();
    }

    // A successful callback records the decision at the adapter. Scope refusals
    // must not consume the prompt or mint a reusable adapter authorization.
    for reason in ["stale_route", "stale_workspace", "stale_generation", "unsupported_profile"] {
        let mut stale = identity.clone();
        match reason {
            "stale_route" => stale.route_generation = Some(999),
            "stale_workspace" => stale.workspace = Some("/private/workspace-canary".into()),
            "stale_generation" => stale.execution_generation += 1,
            _ => stale.profile = "private-profile-canary".into(),
        }
        super::lock(&session.view).approvals.get_mut("tool-once").unwrap().identity = Some(stale);
        let refused = gateway.shared.answer_prompt_checked(
            &session, "tool-once", identity.execution_generation, &super::messaging::Response::Approve,
            None, &EffectActor::operator(None),
            || panic!("adapter persisted a refused decision"),
        ).unwrap_err();
        assert_eq!(refused.data["reason"], reason);
        assert!(!refused.value().to_string().contains("canary"));
        assert!(decided.try_recv().is_err());
    }
    super::lock(&session.view).approvals.get_mut("tool-once").unwrap().identity = Some(identity);

    // The operator that admitted the turn settles it on the same transport.
    let settled = native
        .request(
            "approval.respond",
            json!({"session_id":sid,"prompt_id":"tool-once","execution_generation":0,"choice":"once"}),
        )
        .await
        .unwrap();
    assert_eq!(settled["status"], "resolved");
    assert_eq!(decided.try_recv(), Ok(true));
    super::lock(&session.view).running = false;
    native.close();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn only_the_current_parent_generation_can_stop_pending_automatic_recovery() {
    use super::client::{ClientOptions, GatewayClient};
    let profile = tempfile::tempdir().unwrap();
    let gateway = Gateway::start(GatewayConfig::new(profile.path(), Config::default())).await.unwrap();
    let client = GatewayClient::new(ClientOptions::default());
    let ticket = gateway.shared.issue_ticket().unwrap();
    client.connect_local_grant(&gateway.http_url(), &ticket).await.unwrap();
    let created = client.request("session.create", json!({"title":"Interrupted owner"})).await.unwrap();
    let parent = created["session_id"].as_str().unwrap();
    let params = json!({"session_id":parent});
    client.request("session.close", params.clone()).await.unwrap();
    let dir = gateway.shared.library.session_dir(parent).unwrap();
    let pending = json!({"child":{
        "id":"child","delegation_id":"batch","status":"running","background":true,
        "recovery":{"scope":vec![1;32],"attempts":0,"automatic":false,"stopped":false,"recovered":false}
    }});
    fs::write(dir.join("delegations.json"), serde_json::to_vec(&pending).unwrap()).unwrap();
    let resumed = client.request("session.resume", params.clone()).await.unwrap();
    let generation = resumed["execution_generation"].as_u64().unwrap();
    let interrupt = |generation| json!({"session_id":parent,"execution_generation":generation});
    assert!(client.request("session.interrupt", interrupt(generation + 1)).await.is_err());
    let ready = client.request("delegation.list", params.clone()).await.unwrap();
    assert_eq!(ready["results"][0]["stopped"], false);
    assert!(ready["results"][0].get("scope").is_none());
    client.request("session.interrupt", interrupt(generation)).await.unwrap();
    client.request("session.close", params.clone()).await.unwrap();
    client.request("session.resume", params.clone()).await.unwrap();
    let saved = client.request("delegation.list", params).await.unwrap();
    assert_eq!(saved["results"][0]["stopped"], true);
    assert_eq!(saved["results"][0]["status"], "interrupted");
    assert_eq!(saved["results"][0]["resume_attempts"], 0);
    client.close();
    gateway.shutdown().await.unwrap();
}

async fn assert_stale_listing(client: &super::client::GatewayClient, params: serde_json::Value) {
    let error = client.request("session.list", params).await.unwrap_err();
    assert_eq!(error.reason(), Some("invalid_params"));
    assert_eq!(error.to_string(), "Session list changed. Restart the listing");
}

#[tokio::test]
async fn stored_session_pages_follow_the_last_visible_chat_across_restart() {
    use super::client::{ClientOptions, GatewayClient};
    use super::RunningGateway;

    async fn open(path: &std::path::Path) -> (RunningGateway, GatewayClient) {
        let gateway = Gateway::start(GatewayConfig::new(path, Config::default())).await.unwrap();
        let client = GatewayClient::new(ClientOptions::default());
        let ticket = gateway.shared.issue_ticket().unwrap();
        client.connect_local_grant(&gateway.http_url(), &ticket).await.unwrap();
        (gateway, client)
    }

    let profile = tempfile::tempdir().unwrap();
    let (gateway, client) = open(profile.path()).await;
    let library = &gateway.shared.library;
    let workspace = tempfile::tempdir().unwrap();
    let project = library.create_project(&workspace.path().canonicalize().unwrap(), Some("Reports"), false).unwrap();
    let in_project = library.create_session(Some(&project.id), Some("Report one")).unwrap();
    for title in ["Other", "Report two", "Report three"] {
        library.create_session(None, Some(title)).unwrap();
    }
    let hidden = library.create_session(None, Some("Report hidden")).unwrap();
    library.set_hidden(&hidden.id, true).unwrap();

    let folder = json!({"scope":"stored","workspace":project.path,"query":"Report","limit":1});
    let filtered = client.request("session.list", folder.clone()).await.unwrap();
    assert_eq!(filtered["sessions"][0]["id"], in_project.id);
    assert_eq!(filtered["sessions"][0]["cwd"], json!(project.path));
    assert!(filtered["next_cursor"].is_null());

    let first = json!({"scope":"stored","query":"Report","limit":1});
    let all = client.request("session.list", json!({"scope":"stored","query":"Report"})).await.unwrap();
    assert_eq!(all["sessions"].as_array().unwrap().len(), 3);
    let page = client.request("session.list", first.clone()).await.unwrap();
    assert_eq!(page["sessions"], json!([all["sessions"][0]]));
    let cursor = page["next_cursor"].as_str().expect("more visible chats");
    // Explicit defaults keep the same listing as omitted filters.
    let more = json!({"scope":"stored","query":"Report","cursor":cursor,"limit":2,
                      "archive":"active","include_hidden":false});
    // The anchor is still visible under each of these filters.
    for (key, value) in [("archive", json!("all")), ("include_hidden", json!(true)),
                         ("title", page["sessions"][0]["title"].clone())] {
        let mut changed = more.clone();
        changed[key] = value;
        assert_stale_listing(&client, changed).await;
    }
    assert_stale_listing(&client, json!({"scope":"stored","cursor":cursor})).await;
    assert!(client.request("session.list", json!({"scope":"live","cursor":cursor})).await.is_err());
    assert!(client.request("session.active_list", json!({"cursor":cursor})).await.is_err());
    assert!(client.request("session.active_list", json!({"cursor":false})).await.is_ok());
    assert!(client.request("session.list", json!({"scope":"live","cursor":false})).await.is_ok());
    assert!(client.request("session.list", json!({"scope":"stored","cursor":false})).await.is_err());
    assert!(client.request("session.list", json!({"scope":"stored","cursor":"bad"})).await.is_err());
    client.close();
    gateway.shutdown().await.unwrap();

    let (restarted, client) = open(profile.path()).await;
    let library = &restarted.shared.library;
    let newer = library.create_session(None, Some("Report new")).unwrap();
    let tail = client.request("session.list", more.clone()).await.unwrap();
    library.set_pinned(&newer.id, true).unwrap();
    assert_eq!(tail["profile_name"], page["profile_name"]);
    assert_eq!(client.request("session.list", folder).await.unwrap(), filtered);
    assert_eq!(tail["sessions"], json!([all["sessions"][1], all["sessions"][2]]));
    assert!(tail["next_cursor"].is_null());
    assert_eq!(client.request("session.list", more.clone()).await.unwrap(), tail);
    library.set_hidden(page["sessions"][0]["id"].as_str().unwrap(), true).unwrap();
    assert_stale_listing(&client, more).await;
    client.close();
    restarted.shutdown().await.unwrap();
}

#[tokio::test]
async fn stored_session_pages_leave_the_legacy_wire_unchanged() {
    let home = tempfile::tempdir().unwrap();
    let gateway = Gateway::start(GatewayConfig::new(home.path(), Config::default())).await.unwrap();
    let shared = &gateway.shared;
    shared.library.create_session(None, Some("First")).unwrap();
    shared.library.create_session(None, Some("Second")).unwrap();
    let legacy = super::Peer {
        id: super::new_id(), events: Default::default(), stop: super::CancellationToken::new(),
        canonical: false, local_native: false, principal: None, allow_unattached: false,
        verified_identity: None, member: None, provider_admin: false,
    };
    let reply = shared.list(&json!({"cursor":false,"limit":1}), &legacy, false).await.unwrap();
    assert_eq!(reply["sessions"].as_array().unwrap().len(), 1);
    assert!(reply.get("next_cursor").is_none());
    assert!(shared.list(&json!({"cursor":"page"}), &legacy, false).await.is_err());
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn stored_session_pages_belong_to_one_home_and_listing_grant() {
    use super::client::{ClientOptions, GatewayClient};
    use super::permissions::{SessionGrant, SessionOperation};

    // Reuse the same catalog, including pin order and exact timestamps, at a
    // different default home. Only the serving library distinguishes the two.
    let dir = tempfile::tempdir().unwrap();
    let original = dir.path().join("original");
    let moved = dir.path().join("moved");
    let library = super::Library::open(&original).unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let project = library.create_project(&workspace.path().canonicalize().unwrap(), Some("Shared"), false).unwrap();
    let ids = ["First", "Skipped", "Third"].map(|title| {
        library.create_session(Some(&project.id), Some(title)).unwrap().id
    });
    library.set_pinned(&ids[0], true).unwrap();
    drop(library);
    let mut previous = None;
    for home in [&original, &moved] {
        if home == &moved {
            fs::rename(&original, &moved).unwrap();
        }
        let gateway = Gateway::start(GatewayConfig::new(home, Config::default())).await.unwrap();
        let library = &gateway.shared.library;
        let native = GatewayClient::new(ClientOptions::default());
        let ticket = gateway.shared.issue_ticket().unwrap();
        native.connect_local_grant(&gateway.http_url(), &ticket).await.unwrap();
        let first = json!({"scope":"stored","limit":1});
        let owner = native.request("session.list", first.clone()).await.unwrap();
        assert_eq!(owner["sessions"][0]["id"], ids[0]);
        assert!(owner["next_cursor"].is_string());
        let mut more = first.clone();
        if let Some(other) = previous.take() {
            more["cursor"] = other;
            assert_stale_listing(&native, more.clone()).await;
        }
        previous = Some(owner["next_cursor"].clone());

        // The same chats are visible, but the workspace filter changes the listing.
        let mut folder = json!({"scope":"stored","workspace":project.path,"limit":1});
        let filtered = native.request("session.list", folder.clone()).await.unwrap();
        assert_eq!(filtered["sessions"], owner["sessions"]);
        folder["cursor"] = owner["next_cursor"].clone();
        assert_stale_listing(&native, folder.clone()).await;
        folder["cursor"] = filtered["next_cursor"].clone();
        folder["limit"] = json!(2);
        let rest = native.request("session.list", folder).await.unwrap();
        let rows = rest["sessions"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert!(ids[1..].iter().all(|id| rows.iter().any(|row| row["id"] == *id)));
        assert!(rest["next_cursor"].is_null());

        let reader = SessionGrant {
            actor: "reader".into(),
            sessions: [ids[0].clone(), ids[2].clone()].into(),
            operations: [SessionOperation::Discover, SessionOperation::Read].into(),
        };
        let ticket = gateway.shared.issue_scoped_ticket(reader.clone()).unwrap();
        let scoped = GatewayClient::new(ClientOptions::default());
        scoped.connect_scoped_grant(&gateway.http_url(), &ticket).await.unwrap();
        more["cursor"] = owner["next_cursor"].clone();
        assert_stale_listing(&scoped, more.clone()).await;
        let page = scoped.request("session.list", first).await.unwrap();
        assert_eq!(page["sessions"][0]["id"], ids[0]);
        more["cursor"] = page["next_cursor"].clone();
        let ticket = gateway.shared.issue_scoped_ticket(SessionGrant {
            actor: "other-reader".into(), ..reader
        }).unwrap();
        let other = GatewayClient::new(ClientOptions::default());
        other.connect_scoped_grant(&gateway.http_url(), &ticket).await.unwrap();
        assert_stale_listing(&other, more.clone()).await;
        other.close();

        // A different chat moves ahead of this reader's first pin but is
        // outside their grant. Their visible list has not changed.
        library.set_pinned(&ids[1], true).unwrap();
        library.move_pinned(&ids[1], Some(&ids[0])).unwrap();
        let tail = scoped.request("session.list", more.clone()).await.unwrap();
        library.set_pinned(&ids[1], false).unwrap();
        assert_eq!(tail["sessions"].as_array().unwrap().len(), 1);
        assert_eq!(tail["sessions"][0]["id"], ids[2]);
        assert!(tail["sessions"][0].get("preview").is_none());
        assert!(tail["next_cursor"].is_null());
        library.set_pinned(&ids[2], true).unwrap();
        library.move_pinned(&ids[2], Some(&ids[0])).unwrap();
        assert_stale_listing(&scoped, more).await;
        library.set_pinned(&ids[2], false).unwrap();
        scoped.close();
        native.close();
        gateway.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn reconnect_recovers_delegations_for_the_attached_parent_only() {
    use super::client::{ClientOptions, GatewayClient};
    use super::permissions::{SessionGrant, SessionOperation};
    use mercury_engine::subagents::Progress;
    use std::collections::BTreeMap;

    let profile = tempfile::tempdir().unwrap();
    let gateway = Gateway::start(GatewayConfig::new(profile.path(), Config::from_env())).await.unwrap();
    let client = GatewayClient::new(ClientOptions::default());
    let ticket = gateway.shared.issue_ticket().unwrap();
    client.connect_local_grant(&gateway.http_url(), &ticket).await.unwrap();
    let created = client.request("session.create", json!({"title":"Delegating parent"})).await.unwrap();
    let parent = created["session_id"].as_str().unwrap();
    client.request("session.close", json!({"session_id":parent})).await.unwrap();
    let dir = gateway.shared.library.session_dir(parent).unwrap();
    let ledger = BTreeMap::from([
        ("active".into(), Progress {
            id:"active".into(), delegation_id:"batch".into(), status:"running".into(), ..Default::default()
        }),
        ("finished".into(), Progress {
            id:"finished".into(), delegation_id:"batch".into(), status:"completed".into(),
            summary:Some("Saved answer".into()), task_index:1, ..Default::default()
        }),
    ]);
    let ledger: BTreeMap<String, Progress> = ledger;
    fs::write(dir.join("delegations.json"), serde_json::to_vec(&ledger).unwrap()).unwrap();

    let resumed = client.request("session.resume", json!({"session_id":parent})).await.unwrap();
    assert_eq!(resumed["delegations"][0]["status"], "interrupted");
    assert_eq!(resumed["delegations"][1]["summary"], "Saved answer");
    let batch = client.request("delegation.list", json!({"session_id":parent,"id":"batch"})).await.unwrap();
    assert_eq!(batch["results"].as_array().unwrap().len(), 2);

    let ticket = gateway.shared.issue_scoped_ticket(SessionGrant {
        actor: "limited reader".into(),
        sessions: [parent.to_owned()].into(),
        operations: [SessionOperation::Discover, SessionOperation::Read, SessionOperation::Control].into(),
    }).unwrap();
    let scoped = GatewayClient::new(ClientOptions::default());
    scoped.connect_scoped_grant(&gateway.http_url(), &ticket).await.unwrap();
    let restricted = scoped.request("session.resume", json!({"session_id":parent})).await.unwrap();
    assert!(restricted.get("delegations").is_none());
    for method in ["delegation.list", "delegation.cancel"] {
        assert!(scoped.request(method, json!({"session_id":parent,"id":"batch"})).await.is_err());
    }
    // A scoped principal follows the sibling session rules for its granted
    // session only: list/interrupt answer, foreign sessions and the
    // profile-wide delegation doors refuse, and the roster stays empty
    // because no granted child is live.
    let listed = scoped.request("subagent.list", json!({"session_id":parent})).await.unwrap();
    assert_eq!(listed["subagents"], json!([]));
    assert_eq!(listed["delegations"].as_array().unwrap().len(), 1);
    assert_eq!(listed["delegations"][0]["delegation_id"], "batch");
    let settled = scoped.request("subagent.interrupt", json!({"session_id":parent,"subagent_id":"active"})).await.unwrap();
    assert_eq!(settled, json!({"found":false,"subagent_id":"active"}));
    assert!(scoped.request("subagent.list", json!({"session_id":"no-such-session"})).await.is_err());
    assert!(scoped.request("subagent.interrupt", json!({"session_id":"no-such-session","subagent_id":"active"})).await.is_err());
    assert_eq!(scoped.request("subagent.roster", json!({})).await.unwrap()["sessions"], json!([]));
    assert!(scoped.request("delegation.status", json!({})).await.is_err());
    assert!(scoped.request("delegation.pause", json!({"paused":true})).await.is_err());
    scoped.close();

    let other = client.request("session.create", json!({"title":"Independent conversation"})).await.unwrap();
    let other = other["session_id"].as_str().unwrap();
    let result = client.request("delegation.cancel", json!({"session_id":other,"id":"batch"})).await.unwrap();
    assert_eq!(result["results"], json!([]));
    assert_eq!(result["cancelled"], 0);
    client.close();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn plugin_inventory_reports_revocation_and_keeps_the_saved_enablement() {
    use super::client::{ClientOptions, GatewayClient};
    use mercury_engine::plugins::{CatalogEntry, Installed, PluginPolicy, PluginProvenance, PluginSource, Revocation, write_policy};
    let profile = tempfile::tempdir().unwrap();
    let root = profile.path();
    let checkout = root.join("plugins/portable-fixture");
    fs::create_dir_all(&checkout).unwrap();
    fs::write(checkout.join("plugin.json"), r#"{"name":"portable-fixture"}"#).unwrap();
    fs::write(checkout.join("mcp.json"), r#"{"mcpServers":{"fixture":{"type":"streamable-http","url":"http://127.0.0.1:1/mcp"}}}"#).unwrap();
    let source = PluginSource::from_catalog(&CatalogEntry {
        repo: "https://example.test/fixtures/portable".into(),
        sha: "f".repeat(40),
        ..Default::default()
    }).unwrap();
    let record = Installed {
        name: "portable-fixture".into(), sha: source.commit.clone(), enabled: true,
        servers: vec!["fixture".into()],
        provenance: Some(PluginProvenance::capture(source, &checkout, &[], None).unwrap()),
        ..Default::default()
    };
    fs::write(root.join("plugins/installed.json"), serde_json::to_vec(&[record]).unwrap()).unwrap();
    let gateway = Gateway::start(GatewayConfig::new(root, Config::from_env())).await.unwrap();
    let client = GatewayClient::new(ClientOptions::default());
    let ticket = gateway.shared.issue_ticket().unwrap();
    client.connect_local_grant(&gateway.http_url(), &ticket).await.unwrap();
    let list = client.request("plugins.list", json!({})).await.unwrap();
    assert_eq!(list["plugins"][0]["provenance"]["state"], "trusted");
    assert_eq!(list["portable_mcp_servers"], json!(["fixture"]));
    assert_eq!(list["contract"]["contract"], "hermes.plugin.sdk");
    assert_eq!(list["contract"]["version"], 1);
    assert_eq!(list["contract"]["unsupported"], json!(["model_provider", "terminal_provider",
        "browser_provider", "secret_store", "cron", "delegation", "desktop"]),
        "the extension contract travels with the inventory");
    assert_eq!(list["plugins"][0]["unsupported"], json!([]),
        "a plugin with nothing refused reports an empty list");

    write_policy(root, &PluginPolicy {
        revocations: vec![Revocation::Plugin { name: "portable-fixture".into() }],
        ..Default::default()
    }).unwrap();
    let list = client.request("plugins.list", json!({})).await.unwrap();
    assert_eq!(list["plugins"][0]["enabled"], true);
    assert_eq!(list["plugins"][0]["provenance"]["state"], "revoked");
    assert_eq!(list["portable_mcp_servers"], json!([]));
    let mcp = client.request("mcp.servers.list", json!({})).await.unwrap();
    let row = mcp["servers"].as_array().unwrap().iter()
        .find(|row| row["plugin"] == "portable-fixture").unwrap();
    assert_eq!(row["enabled"], false);
    assert_eq!(row["provenance"]["state"], "revoked");
}

#[tokio::test]
async fn deleting_a_bot_releases_its_embedded_python_file_lock() {
    use super::client::{ClientOptions, GatewayClient};
    use mercury_engine::plugins::{Installed, python_host};

    if python_host().is_none() {
        eprintln!("Build mercury-python-host to exercise the embedded plugin in this test");
        return;
    }

    let profile = tempfile::tempdir().unwrap();
    let gateway = Gateway::start(GatewayConfig::new(profile.path(), Config::from_env()))
        .await
        .unwrap();
    let library = &gateway.shared.library;
    let bot = library.create_bot("Lock Fixture", "", "", "").unwrap();
    let home = library.bot_profile(&bot.name).unwrap();
    let plugins = home.join("plugins");
    let plugin = plugins.join("hold-file");
    fs::create_dir_all(&plugin).unwrap();
    fs::write(plugin.join("plugin.yaml"), "name: hold-file\nversion: 1.0.0\n").unwrap();
    fs::write(
        plugin.join("__init__.py"),
        r#"
from pathlib import Path
import os

def register(ctx):
    global held
    held = (Path(os.environ["PLUGIN_DATA"]) / "held.txt").open("w")
    held.write("held by the embedded plugin")
    held.flush()
"#,
    )
    .unwrap();
    super::install_python_fixture(&home, Installed {
        name: "hold-file".into(),
        title: "Hold file".into(),
        enabled: true,
        servers: vec!["python".into()],
        ..Default::default()
    });

    let runtime = gateway.shared.plugin_runtime(&home).await;
    let statuses = runtime.inventory().await;
    assert_eq!(statuses.len(), 1);
    assert!(statuses[0].issue.is_none(), "{:?}", statuses[0].issue);
    let held = home.join("plugin-data/hold-file/held.txt");
    assert!(held.is_file());
    // Unix permits unlinking an open file. Only Windows can assert the sharing violation.
    #[cfg(windows)]
    assert!(fs::remove_file(&held).is_err(), "the plugin must hold the file open");

    let client = GatewayClient::new(ClientOptions::default());
    let ticket = gateway.shared.issue_ticket().unwrap();
    client.connect_local_grant(&gateway.http_url(), &ticket).await.unwrap();
    let result = client.request("catalog.bot.delete", json!({"name": bot.name})).await.unwrap();
    assert_eq!(result["deleted"], true);
    assert!(!home.exists());
    assert!(runtime.inventory().await.is_empty());

    client.close();
    gateway.shutdown().await.unwrap();
}

fn request(id: u64, method: &str, params: Value) -> Message {
    Message::Text(
        json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
            .to_string()
            .into(),
    )
}

fn response(frame: Message) -> Value {
    match frame {
        Message::Text(text) => serde_json::from_str(&text).unwrap(),
        other => panic!("expected JSON-RPC response, got {other:?}"),
    }
}

#[tokio::test]
async fn closing_a_stalled_writer_has_a_deadline() {
    use std::{
        convert::Infallible,
        pin::Pin,
        sync::atomic::{AtomicUsize, Ordering},
        task::{Context, Poll},
    };

    struct StalledWriter(AtomicUsize);
    impl futures_util::Sink<()> for StalledWriter {
        type Error = Infallible;

        fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> { Poll::Ready(Ok(())) }
        fn start_send(self: Pin<&mut Self>, _: ()) -> Result<(), Self::Error> { Ok(()) }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> { Poll::Ready(Ok(())) }
        fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Poll::Pending
        }
    }

    let mut writer = StalledWriter(AtomicUsize::new(0));
    timeout(super::SOCKET_CLOSE_TIMEOUT + Duration::from_secs(1), super::close_websocket(&mut writer))
        .await.expect("a peer that stops reading must not stall teardown");
    assert!(writer.0.load(Ordering::Relaxed) > 0);
}

#[tokio::test]
async fn keepalives_are_serviced_during_ordered_shell_capture() {
    let profile = tempfile::tempdir().unwrap();
    let cwd = profile.path().join("workspace");
    fs::create_dir(&cwd).unwrap();
    #[cfg(windows)]
    let capture = {
        if !std::process::Command::new("python.exe")
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success())
        {
            return;
        }
        fs::write(
            cwd.join("capture.py"),
            "from pathlib import Path\nimport time\nPath('started').touch()\nfor _ in range(400):\n    if Path('release').exists():\n        break\n    time.sleep(0.02)\nprint('complete')\n",
        )
        .unwrap();
        "python.exe capture.py"
    };
    #[cfg(unix)]
    let capture = "echo ready > started; sleep 5; echo complete";

    let gateway = Gateway::start(GatewayConfig::new(profile.path(), Config::from_env()))
        .await
        .unwrap();
    let ticket = gateway.shared.issue_ticket().unwrap();
    let mut upgrade = format!("{}?native_dial=1", gateway.websocket_url())
        .into_client_request()
        .unwrap();
    upgrade.headers_mut().insert(
        "sec-websocket-protocol",
        HeaderValue::from_str(&format!("{PROTOCOL}, {TICKET_PREFIX}{ticket}")).unwrap(),
    );
    let (mut socket, _) = connect_async(upgrade).await.unwrap();
    let ready = response(socket.next().await.unwrap().unwrap());
    assert_eq!(ready["params"]["type"], "gateway.ready");

    socket
        .send(request(
            1,
            "session.create",
            json!({"source":"tui","cwd":cwd}),
        ))
        .await
        .unwrap();
    let session = response(socket.next().await.unwrap().unwrap());
    let id = session["result"]["session_id"].as_str().unwrap();
    socket
        .send(request(
            2,
            "shell.exec",
            json!({"session_id":id,"command":capture}),
        ))
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while !cwd.join("started").is_file() {
        assert!(Instant::now() < deadline, "shell capture never started");
        sleep(Duration::from_millis(10)).await;
    }
    socket
        .send(request(3, "runtime.describe", json!({})))
        .await
        .unwrap();
    let wire_ping = b"shell keepalive";
    socket
        .send(Message::Ping(wire_ping.to_vec().into()))
        .await
        .unwrap();
    let pong = timeout(Duration::from_secs(2), socket.next())
        .await
        .expect("WebSocket ping stalled behind shell capture")
        .unwrap()
        .unwrap();
    assert_eq!(pong, Message::Pong(wire_ping.to_vec().into()));

    socket
        .send(request(4, "gateway.ping", json!({})))
        .await
        .unwrap();
    let pong = response(
        timeout(Duration::from_secs(2), socket.next())
            .await
            .expect("gateway.ping stalled behind shell capture")
            .unwrap()
            .unwrap(),
    );
    assert_eq!(pong["id"], 4);
    assert_eq!(pong["result"]["ok"], true);

    // Exceed the pending request capacity while capture is still ahead of the burst.
    for id in 5..=16 {
        socket
            .send(request(id, "runtime.describe", json!({})))
            .await
            .unwrap();
    }

    #[cfg(windows)]
    fs::write(cwd.join("release"), "").unwrap();
    timeout(Duration::from_secs(8), async {
        let capture = response(socket.next().await.unwrap().unwrap());
        assert_eq!(capture["id"], 2);
        assert_eq!(
            capture["result"]["stdout"].as_str().unwrap().trim(),
            "complete"
        );
        for id in std::iter::once(3).chain(5..=16) {
            let describe = response(socket.next().await.unwrap().unwrap());
            assert_eq!(describe["id"], id);
            assert!(describe["result"]["profile_id"].is_string());
        }
    })
    .await
    .unwrap();
    socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn a_backed_up_subscription_gets_a_recoverable_gap_while_its_sibling_continues() {
    use super::client::{ClientMessage, ClientOptions, GatewayClient};

    let profile = tempfile::tempdir().unwrap();
    let gateway = Gateway::start(GatewayConfig::new(
        profile.path(),
        Config {
            kind: Default::default(),
            commandcode_env_zdr: None,
            cliproxyapi: None,
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "fixture".into(),
            api_key: String::new(),
        },
    ))
    .await
    .unwrap();
    let a = gateway
        .shared
        .library
        .create_session(None, Some("Backed-up A"))
        .unwrap()
        .id;
    let b = gateway
        .shared
        .library
        .create_session(None, Some("Sibling B"))
        .unwrap()
        .id;
    let client = GatewayClient::new(ClientOptions {
        heartbeat_interval: Duration::ZERO,
        heartbeat_deadline: Duration::ZERO,
        ..ClientOptions::default()
    });
    let mut events = client.subscribe();
    let ticket = gateway.shared.issue_ticket().unwrap();
    client.connect_local_grant(&gateway.http_url(), &ticket).await.unwrap();
    client.request("session.resume", json!({"session_id":a})).await.unwrap();
    client.request("session.resume", json!({"session_id":b})).await.unwrap();

    let session_a = gateway.shared.session(&a).await.unwrap();
    let session_b = gateway.shared.session(&b).await.unwrap();
    for index in 0..300 {
        gateway.shared.emit(&session_a, "message.delta", json!({"text":"a","offset":index}));
    }
    gateway.shared.emit(&session_b, "message.complete", json!({"status":"complete","text":"Sibling B"}));

    let mut gap = None;
    let mut sibling = None;
    while gap.is_none() || sibling.is_none() {
        let message = timeout(Duration::from_secs(5), events.recv()).await.expect("gateway event timed out").expect("gateway event stream closed");
        let ClientMessage::Event(event) = message else { continue };
        if event["type"] == "session.replay_gap" && event["session_id"] == a {
            gap = Some(event);
        } else if event["type"] == "message.complete" && event["session_id"] == b {
            sibling = Some(event);
        }
    }
    let gap = gap.unwrap();
    assert_eq!(gap["session_id"], a);
    assert!(gap.get("seq").is_none() || gap["seq"].is_null());
    assert_eq!(gap["payload"]["snapshot_required"], true);
    assert_eq!(gap["payload"]["reason"], "backpressure");
    assert!(gap["payload"]["latest_seq"].as_u64().unwrap() >= 257);
    assert!(gap["payload"]["replay_epoch"].is_string());
    assert_eq!(sibling.unwrap()["payload"]["text"], "Sibling B");
    assert_eq!(client.request("gateway.ping", json!({})).await.unwrap()["ok"], true);

    let resumed = client.request("session.resume", json!({"session_id":a})).await.unwrap();
    assert_eq!(resumed["session_id"], a);
    assert_eq!(resumed["snapshot_required"], true);
    gateway.shared.emit(&session_a, "message.complete", json!({"status":"complete","text":"A after gap"}));
    loop {
        let message = timeout(Duration::from_secs(5), events.recv()).await.expect("post-resume event timed out").expect("post-resume event stream closed");
        let ClientMessage::Event(event) = message else { continue };
        if event["type"] == "message.complete" && event["session_id"] == a {
            assert_eq!(event["payload"]["text"], "A after gap");
            break;
        }
    }
    client.close();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn prompt_background_admits_a_background_receipt() {
    use super::client::{ClientError, ClientOptions, GatewayClient};
    use super::lock;

    let profile = tempfile::tempdir().unwrap();
    let gateway = Gateway::start(GatewayConfig::new(
        profile.path(),
        Config {
            kind: Default::default(),
            commandcode_env_zdr: None,
            cliproxyapi: None,
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "fixture".into(),
            api_key: String::new(),
        },
    ))
    .await
    .unwrap();
    let client = GatewayClient::new(ClientOptions {
        heartbeat_interval: Duration::ZERO,
        heartbeat_deadline: Duration::ZERO,
        ..ClientOptions::default()
    });
    let ticket = gateway.shared.issue_ticket().unwrap();
    client.connect_local_grant(&gateway.http_url(), &ticket).await.unwrap();
    let created = client.request("session.create", json!({"title":"Background target"})).await.unwrap();
    let sid = created["session_id"].as_str().unwrap().to_owned();

    let receipt = client
        .request(
            "prompt.background",
            json!({"session_id":sid,"submission_id":"bg-test-1","text":"run in background"}),
        )
        .await
        .unwrap();
    let admission_id = receipt["admission_id"].as_str().unwrap().to_owned();
    assert!(!admission_id.is_empty());
    assert_eq!(receipt["task_id"], "bg-test-1");
    assert_eq!(receipt["ref"]["session_id"], sid);

    // The admission carries the Background origin marker (a pinned-route flag
    // the Chat origin leaves unset) rather than a foreground chat admission.
    let live = gateway.shared.session(&sid).await.unwrap();
    {
        let view = lock(&live.view);
        let stored = view
            .authority
            .receipts
            .iter()
            .find(|receipt| receipt.input_id.as_deref() == Some("bg-test-1"))
            .expect("background admission is retained");
        assert_eq!(stored.id, admission_id);
        assert_eq!(stored.text, "run in background");
        assert_eq!(stored.model_route_pinned, Some(false));
        assert!(!stored.unattended);
    }

    // Retrying the same submission identity returns the same receipt.
    let retry = client
        .request(
            "prompt.background",
            json!({"session_id":sid,"submission_id":"bg-test-1","text":"run in background"}),
        )
        .await
        .unwrap();
    assert_eq!(retry["admission_id"], admission_id);

    // Identical content from a different actor cannot read back the owner's
    // admission by reusing its key, even through the foreground RPC.
    let ticket = gateway.shared.issue_scoped_ticket(super::SessionGrant {
        actor: "foreign-actor-canary".into(),
        sessions: [sid.clone()].into(),
        operations: [super::SessionOperation::Read, super::SessionOperation::Submit].into(),
    }).unwrap();
    let scoped = GatewayClient::new(ClientOptions::default());
    scoped.connect_scoped_grant(&gateway.http_url(), &ticket).await.unwrap();
    scoped.request("session.resume", json!({"session_id":sid})).await.unwrap();
    for method in ["prompt.background", "prompt.submit"] {
        let error = scoped.request(method, json!({
            "session_id":sid, "submission_id":"bg-test-1", "text":"run in background",
        })).await.unwrap_err();
        assert_eq!(error.reason(), Some("admission_conflict"));
        assert!(!error.to_string().contains("foreign-actor-canary"));
    }
    scoped.close();

    // Without a caller identity the gateway mints a bg_ task id (upstream shape).
    let generated = client
        .request(
            "prompt.background",
            json!({"session_id":sid,"text":"second background task"}),
        )
        .await
        .unwrap();
    let task_id = generated["task_id"].as_str().unwrap();
    assert!(task_id.starts_with("bg_"), "{generated}");
    {
        let view = lock(&live.view);
        assert!(view
            .authority
            .receipts
            .iter()
            .any(|receipt| receipt.input_id.as_deref() == Some(task_id)));
    }

    for params in [
        json!({"session_id":sid}),
        json!({"session_id":sid,"text":"  "}),
        json!({"session_id":sid,"text":"ok","submission_id":"x".repeat(257)}),
    ] {
        let error = client.request("prompt.background", params).await.unwrap_err();
        assert!(
            matches!(&error, ClientError::Rpc { code: Some(-32602), data, .. } if data["reason"] == "invalid_params"),
            "expected invalid_params like prompt.submit, got {error:?}"
        );
    }

    // prompt.submit keeps its own error shape for the same bad text.
    let error = client
        .request("prompt.submit", json!({"session_id":sid,"text":""}))
        .await
        .unwrap_err();
    assert!(
        matches!(&error, ClientError::Rpc { code: Some(-32602), data, .. } if data["reason"] == "invalid_params"),
        "expected invalid_params from prompt.submit, got {error:?}"
    );

    client.close();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn session_cwd_set_reroots_the_live_engine_and_resume_honors_it() {
    use super::client::{ClientError, ClientOptions, GatewayClient};
    use super::{Settings, lock};

    let profile = tempfile::tempdir().unwrap();
    let root = profile.path().to_owned();
    let old_dir = tempfile::tempdir().unwrap();
    let new_dir = tempfile::tempdir().unwrap();
    let canonical_new = new_dir.path().canonicalize().unwrap();
    let canonical_old = old_dir.path().canonicalize().unwrap();

    let gateway = Gateway::start(GatewayConfig::new(&root, Config::from_env())).await.unwrap();
    let client = GatewayClient::new(ClientOptions::default());
    let ticket = gateway.shared.issue_ticket().unwrap();
    client.connect_local_grant(&gateway.http_url(), &ticket).await.unwrap();
    let created = client.request("session.create", json!({
        "title":"Cwd fixture", "cwd": old_dir.path().to_str().unwrap()
    })).await.unwrap();
    let sid = created["session_id"].as_str().unwrap().to_owned();
    client.request("session.resume", json!({"session_id":sid})).await.unwrap();
    let live = gateway.shared.session(&sid).await.unwrap();
    assert_eq!(live.engine.lock().await.workspace_root(), canonical_old.as_path());

    // A missing directory and an unknown session fail like sibling mutations.
    let error = client.request("session.cwd.set", json!({
        "session_id":sid, "cwd": new_dir.path().join("missing")
    })).await.unwrap_err();
    assert!(
        matches!(&error, ClientError::Rpc { code: Some(-32602), data, .. } if data["reason"] == "invalid_params"),
        "expected invalid_params for a missing cwd, got {error:?}"
    );
    assert!(client.request("session.cwd.set", json!({
        "session_id":"no-such-session", "cwd": new_dir.path()
    })).await.is_err());
    // Shape probe: {} lacks session_id/cwd and is refused before any effect.
    assert!(client.request("session.cwd.set", json!({})).await.is_err());
    assert_eq!(live.engine.lock().await.workspace_root(), canonical_old.as_path());

    // A running turn refuses the move and the live root stays put.
    lock(&live.view).running = true;
    let error = client.request("session.cwd.set", json!({
        "session_id":sid, "cwd": new_dir.path()
    })).await.unwrap_err();
    assert!(
        matches!(&error, ClientError::Rpc { code: Some(4001), data, .. } if data["reason"] == "session_busy"),
        "expected session_busy, got {error:?}"
    );
    lock(&live.view).running = false;
    assert_eq!(live.engine.lock().await.workspace_root(), canonical_old.as_path());

    let info = client.request("session.cwd.set", json!({
        "session_id":sid, "cwd": new_dir.path()
    })).await.unwrap();
    assert_eq!(info["cwd"].as_str().unwrap(), canonical_new.to_string_lossy());
    // The accessor real turns read now reports the new root.
    assert_eq!(live.engine.lock().await.workspace_root(), canonical_new.as_path());
    let readback = client.request("session.info", json!({"session_id":sid})).await.unwrap();
    assert_eq!(readback["cwd"], info["cwd"]);

    let dir = gateway.shared.library.session_dir(&sid).unwrap();
    let saved = Settings::read(&dir).unwrap();
    assert_eq!(saved.cwd.as_deref(), Some(canonical_new.as_path()));
    assert!(saved.cwd_explicit);

    client.close();
    gateway.shutdown().await.unwrap();
    drop(live);

    // Reopen from disk in a fresh gateway: the explicit cwd wins.
    let gateway = Gateway::start(GatewayConfig::new(&root, Config::from_env())).await.unwrap();
    let client = GatewayClient::new(ClientOptions::default());
    let ticket = gateway.shared.issue_ticket().unwrap();
    client.connect_local_grant(&gateway.http_url(), &ticket).await.unwrap();
    let resumed = client.request("session.resume", json!({"session_id":sid})).await.unwrap();
    assert_eq!(resumed["info"]["cwd"].as_str().unwrap(), canonical_new.to_string_lossy());
    let reopened = gateway.shared.session(&sid).await.unwrap();
    assert_eq!(reopened.engine.lock().await.workspace_root(), canonical_new.as_path());
    client.close();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn session_cwd_set_on_a_project_session_survives_resume() {
    use super::client::{ClientOptions, GatewayClient};

    let profile = tempfile::tempdir().unwrap();
    let root = profile.path().to_owned();
    let project_dir = tempfile::tempdir().unwrap();
    let outside_dir = tempfile::tempdir().unwrap();
    let canonical_project = project_dir.path().canonicalize().unwrap();
    let canonical_outside = outside_dir.path().canonicalize().unwrap();

    let gateway = Gateway::start(GatewayConfig::new(&root, Config::from_env())).await.unwrap();
    let project = gateway.shared.library
        .create_project(&canonical_project, Some("Cwd project"), false)
        .unwrap();
    let client = GatewayClient::new(ClientOptions::default());
    let ticket = gateway.shared.issue_ticket().unwrap();
    client.connect_local_grant(&gateway.http_url(), &ticket).await.unwrap();
    let created = client.request("session.create", json!({
        "title":"Project cwd fixture", "project_id": project.id
    })).await.unwrap();
    let sid = created["session_id"].as_str().unwrap().to_owned();
    client.request("session.resume", json!({"session_id":sid})).await.unwrap();
    let live = gateway.shared.session(&sid).await.unwrap();
    assert_eq!(live.engine.lock().await.workspace_root(), canonical_project.as_path());

    let info = client.request("session.cwd.set", json!({
        "session_id":sid, "cwd": outside_dir.path()
    })).await.unwrap();
    assert_eq!(info["cwd"].as_str().unwrap(), canonical_outside.to_string_lossy());
    assert_eq!(info["project_id"].as_str().unwrap(), project.id);
    assert_eq!(live.engine.lock().await.workspace_root(), canonical_outside.as_path());

    client.close();
    gateway.shutdown().await.unwrap();
    drop(live);

    // Upstream pins an explicit cwd across resume, so the project workspace
    // does not reclaim this session; membership is unchanged.
    let gateway = Gateway::start(GatewayConfig::new(&root, Config::from_env())).await.unwrap();
    let client = GatewayClient::new(ClientOptions::default());
    let ticket = gateway.shared.issue_ticket().unwrap();
    client.connect_local_grant(&gateway.http_url(), &ticket).await.unwrap();
    let resumed = client.request("session.resume", json!({"session_id":sid})).await.unwrap();
    assert_eq!(resumed["info"]["cwd"].as_str().unwrap(), canonical_outside.to_string_lossy());
    assert_eq!(resumed["info"]["project_id"].as_str().unwrap(), project.id);
    let reopened = gateway.shared.session(&sid).await.unwrap();
    assert_eq!(reopened.engine.lock().await.workspace_root(), canonical_outside.as_path());
    client.close();
    gateway.shutdown().await.unwrap();
}

/// Replacing the profile's provider record tells every connected client that the model catalog it
/// may be showing is stale, with the empty payload an older client ignores.
#[tokio::test]
async fn replacing_the_provider_announces_a_stale_model_catalog() {
    use super::client::{ClientMessage, ClientOptions, GatewayClient};

    let profile = tempfile::tempdir().unwrap();
    let gateway = Gateway::start(GatewayConfig::new(profile.path(), Config::from_env()))
        .await
        .unwrap();
    let client = GatewayClient::new(ClientOptions::default());
    let mut events = client.subscribe();
    let ticket = gateway.shared.issue_ticket().unwrap();
    client.connect_local_grant(&gateway.http_url(), &ticket).await.unwrap();

    let applied = client
        .request(
            "provider.set",
            json!({"base_url":"https://openrouter.ai/api/v1","model":"anthropic/claude-sonnet-4",
                "api_key":"fixture-key","kind":"auto"}),
        )
        .await
        .unwrap();
    assert_eq!(applied["model"], "anthropic/claude-sonnet-4");

    // The client hands back the event's params object, so the notice is the `type`/`payload` pair
    // the socket published.
    let event = timeout(Duration::from_secs(5), async {
        loop {
            match events.recv().await {
                Ok(ClientMessage::Event(event)) if event["type"] == "model_catalog.changed" => return event,
                Ok(_) => {}
                Err(error) => panic!("the client stopped receiving: {error}"),
            }
        }
    })
    .await
    .expect("provider.set must announce the replaced model catalog");
    assert_eq!(event["payload"], json!({}), "the payload names nothing a client must trust");
    assert!(event["session_id"].is_null(), "the notice belongs to the gateway, not one session");

    client.close();
    gateway.shutdown().await.unwrap();
}


/// The notice is about the catalog's owner, not about every write: applying the record the
/// gateway already holds, or only moving the selected model, leaves open pickers alone; a new
/// route still tells them the list they show is stale.
#[tokio::test]
async fn reapplying_the_same_provider_does_not_announce_the_catalog_again() {
    use super::client::{ClientMessage, ClientOptions, GatewayClient};
    use tokio::sync::broadcast::Receiver;

    async fn notice(events: &mut Receiver<ClientMessage>, wait: Duration) -> Option<Value> {
        timeout(wait, async {
            loop {
                match events.recv().await {
                    Ok(ClientMessage::Event(event)) if event["type"] == "model_catalog.changed" => {
                        return Some(event)
                    }
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                }
            }
        })
        .await
        .ok()
        .flatten()
    }

    let profile = tempfile::tempdir().unwrap();
    let gateway = Gateway::start(GatewayConfig::new(profile.path(), Config::from_env()))
        .await
        .unwrap();
    let client = GatewayClient::new(ClientOptions::default());
    let mut events = client.subscribe();
    let ticket = gateway.shared.issue_ticket().unwrap();
    client.connect_local_grant(&gateway.http_url(), &ticket).await.unwrap();

    let record = json!({
        "base_url": "https://opencode.ai/inference/go",
        "model": "kimi-k3",
        "api_key": "fixture-key",
        "kind": "opencode_go",
        "protocol": "responses",
        "api_base_url": "https://opencode.ai/inference/go/openai/v1",
        "reasoning_efforts": ["low", "high"]
    });
    client.request("provider.set", record.clone()).await.unwrap();
    assert!(
        notice(&mut events, Duration::from_secs(5)).await.is_some(),
        "the first write replaces the provider record"
    );

    // The identical endpoint, model and credential again: nothing changed, no notice.
    client.request("provider.set", record).await.unwrap();
    assert!(
        notice(&mut events, Duration::from_millis(750)).await.is_none(),
        "an identical write leaves the catalog alone"
    );

    // Only the selection moved: the list still belongs to the same owner.
    client
        .request(
            "provider.set",
            json!({
                "base_url": "https://opencode.ai/inference/go",
                "model": "glm-5",
                "api_key": "fixture-key",
                "kind": "opencode_go",
                "protocol": "responses",
                "api_base_url": "https://opencode.ai/inference/go/openai/v1",
                "reasoning_efforts": ["low", "high"]
            }),
        )
        .await
        .unwrap();
    assert!(
        notice(&mut events, Duration::from_millis(750)).await.is_none(),
        "moving the selected model is not a catalog change"
    );

    // A changed route is a changed catalog input and still propagates.
    client
        .request(
            "provider.set",
            json!({
                "base_url": "https://opencode.ai/inference/go",
                "model": "glm-5",
                "api_key": "fixture-key",
                "kind": "opencode_go",
                "protocol": "messages",
                "api_base_url": "https://opencode.ai/inference/go/anthropic/v1",
                "reasoning_efforts": ["low"]
            }),
        )
        .await
        .unwrap();
    let event = notice(&mut events, Duration::from_secs(5))
        .await
        .expect("a changed route announces the catalog");
    assert_eq!(event["payload"], json!({}), "the payload names nothing a client must trust");
    assert!(event["session_id"].is_null(), "the notice belongs to the gateway, not one session");

    client.close();
    gateway.shutdown().await.unwrap();
}
