use super::*;
use crate::stock_plugins::PromptHistoryPlugin;
use uuid::Uuid;

fn fixture() -> PromptHistoryPlugin {
    PromptHistoryPlugin {
        consent: |root| root.join("enabled").is_file().then(Uuid::nil),
        list: |root, _| Ok(vec![std::fs::read_to_string(root.join("sent"))?]),
        add: |root, _, text| {
            std::fs::write(root.join("sent"), text)?;
            Ok(true)
        },
    }
}

async fn start(root: &Path, plugin: Option<PromptHistoryPlugin>) -> RunningGateway {
    let mut config = GatewayConfig::new(
        root,
        Config {
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "fixture".into(),
            api_key: String::new(),
            ..Default::default()
        },
    );
    config.prompt_history = plugin;
    Gateway::start(config).await.unwrap()
}

async fn methods(shared: &Arc<Shared>, caller: &Peer) -> Vec<String> {
    let result = shared
        .dispatch("rpc.discover", &json!({}), caller)
        .await
        .unwrap();
    result["methods"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .filter(|name| name.starts_with("prompt.history."))
        .map(str::to_owned)
        .collect()
}

#[tokio::test]
async fn missing_and_disabled_history_leave_chat_available_and_skip_the_plugin() {
    for installed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let gateway = start(root, installed.then(fixture)).await;
        let owner = peer(true);
        let shared = &gateway.shared;
        if !installed {
            std::fs::write(root.join("enabled"), "").unwrap();
        }
        assert!(methods(shared, &owner).await.is_empty());
        for method in ["prompt.history.list", "prompt.history.add"] {
            let error = shared
                .dispatch(method, &json!({"text":"anything"}), &owner)
                .await
                .unwrap_err();
            assert_eq!(error.code, -32601);
        }
        assert!(!root.join("sent").exists());
        let session = shared
            .dispatch("session.create", &json!({"title":"ordinary chat"}), &owner)
            .await
            .unwrap();
        assert!(session["session_id"].is_string());
        gateway.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn only_the_bound_private_owner_can_discover_or_invoke_history() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let gateway = start(root, Some(fixture())).await;
    let shared = &gateway.shared;
    let owner = peer(true);
    std::fs::write(root.join("enabled"), "").unwrap();
    assert_eq!(
        methods(shared, &owner).await,
        ["prompt.history.list", "prompt.history.add"]
    );
    let mut bot = peer(true);
    bot.principal = Some(Principal::scoped_at_route(
        shared.profile_id.clone(),
        SessionGrant {
            actor: "bot".into(),
            sessions: ["chat".to_owned()].into(),
            operations: [SessionOperation::Discover, SessionOperation::Submit].into(),
        },
        crate::peer_routes::initial_route_generation(),
    ));
    let mut legacy = peer(true);
    legacy.canonical = false;
    for participant in [peer(false), bot, legacy] {
        assert!(methods(shared, &participant).await.is_empty());
        for method in ["prompt.history.add", "prompt.history.list"] {
            let result = shared
                .dispatch(method, &json!({"text":"blocked"}), &participant)
                .await;
            assert_eq!(result.unwrap_err().code, 4403);
        }
    }
    for params in [
        json!({"profile":"unrelated","text":"blocked"}),
        json!({"profile_id":"elsewhere","text":"blocked"}),
        json!({"generation":"old scope","text":"blocked"}),
        json!({"role":"assistant","text":"blocked"}),
        json!({"session_id":"chat","text":"blocked"}),
        json!({"text":12}),
    ] {
        assert!(
            shared
                .dispatch("prompt.history.add", &params, &owner)
                .await
                .is_err()
        );
    }
    assert!(!root.join("sent").exists());
    let sent = json!({"profile":shared.profile_name,"text":"from this owner"});
    let saved = shared
        .dispatch("prompt.history.add", &sent, &owner)
        .await
        .unwrap();
    assert_eq!(saved, json!({"ok":true}));
    let read = shared
        .dispatch("prompt.history.list", &json!({}), &owner)
        .await
        .unwrap();
    assert_eq!(read, json!({"entries":["from this owner"]}));
    std::fs::remove_file(root.join("enabled")).unwrap();
    assert!(methods(shared, &owner).await.is_empty());
    assert!(
        shared
            .dispatch("prompt.history.list", &json!({}), &owner)
            .await
            .is_err()
    );
    gateway.shutdown().await.unwrap();
}
