use super::*;

fn damage_session_record(root: &std::path::Path, id: &str) {
    mercury_engine::db::open(root)
        .unwrap()
        .execute(
            "UPDATE records SET body = '{' WHERE document = 'catalog' AND kind = 'session' AND id = ?1",
            [id],
        )
        .unwrap();
}

#[tokio::test]
async fn projects_get_ignores_a_damaged_unrelated_catalog_record() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("agent-settings.json"), r#"{"memory_provider":"off"}"#).unwrap();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let shared = gateway.shared.clone();
    let local = peer(true);
    let site = dir.path().join("site");
    fs::create_dir(&site).unwrap();
    let project = shared.library.create_project(&site, Some("Site"), false).unwrap();
    let chat = shared.library.create_session(Some(&project.id), Some("Chat")).unwrap();
    damage_session_record(shared.library.root(), &chat.id);
    assert!(shared.library.projects().is_err(), "the damaged record breaks a full catalog read");
    let got = shared.dispatch("projects.get", &json!({"id":project.id}), &local).await.unwrap();
    assert_eq!(got["project"]["id"], json!(project.id));
    assert_eq!(got["project"]["name"], "Site");
    let missing = shared.dispatch("projects.get", &json!({"id":"project-missing"}), &local).await.unwrap_err();
    assert_eq!(missing.code, 4004);
    drop(shared);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_member_project_get_ignores_a_damaged_unrelated_catalog_record() {
    use reliquary_governance::{
        Assignment, MemberId, MembershipSource, Permission, PolicyChange, PolicyMutation,
        RequestId, RoleDefinition, RoleId, ScopeDefinition, ScopeKind,
    };
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("agent-settings.json"), r#"{"memory_provider":"off"}"#).unwrap();
    let site = dir.path().join("site");
    fs::create_dir(&site).unwrap();
    let mut config = GatewayConfig::new(dir.path(), Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: "fixture".into(), ..Default::default() });
    config.teams_plugin = Some(stock_plugins::TEST_TEAMS);
    let gateway = Gateway::start(config).await.unwrap();
    let shared = gateway.shared.clone();
    let project = shared.library.create_project(&site, Some("Site"), false).unwrap();
    let unrelated = shared.library.create_session(None, Some("Unrelated")).unwrap();
    let identity = auth::mercury::VerifiedIdentity { issuer: "https://accounts.google.com".into(), subject: "project-get-fixture".into() };
    let catalog = shared.auth.teams.initialize(&identity.issuer, reliquary_governance::VerifiedIdentity::from_verified_claims(&identity.issuer, "owner-fixture")).unwrap();
    let owner = catalog.trusted_recovery_actor().unwrap();
    let profile = catalog.profile();
    let scope = crate::teams::resource_scope(profile, ScopeKind::Project, &project.id);
    let (member, role) = (MemberId::new(), RoleId::new());
    catalog.apply(&owner, &PolicyMutation {
        request_id: RequestId::new(),
        expected_revision: catalog.revision().unwrap(),
        changes: vec![
            PolicyChange::SetScope { scope, definition: ScopeDefinition { name: "Site".into(), kind: ScopeKind::Project, rels: Default::default() } },
            PolicyChange::AddMember { member, source: MembershipSource::Teams, identity: identity.policy_binding() },
            PolicyChange::CreateRole {
                role,
                definition: RoleDefinition {
                    name: "Reader".into(),
                    tier: 0,
                    permissions: [Permission::Access, crate::teams::permission("view_project").unwrap(), Permission::ViewSession].into(),
                    scopes: [scope].into(),
                },
            },
            PolicyChange::AssignRole(Assignment { member, role, scope }),
            PolicyChange::SetTeamsEnabled(true),
        ],
    }).unwrap();
    let actor = shared.auth.teams.admit(&identity.policy_binding()).unwrap();
    let peer = Peer {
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
    damage_session_record(shared.library.root(), &unrelated.id);
    assert!(shared.library.projects().is_err(), "the damaged record breaks a full catalog read");
    let got = shared.dispatch("projects.get", &json!({"id":project.id}), &peer).await.unwrap();
    assert_eq!(got["project"]["id"], json!(project.id));
    drop(shared);
    gateway.shutdown().await.unwrap();
}
