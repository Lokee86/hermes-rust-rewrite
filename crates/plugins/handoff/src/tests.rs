use super::*;
use mercury_gateway_core::{
    Gateway, GatewayConfig,
    messaging::{Room, RoomKind, routes::insert_route, storage::Route},
};

#[test]
fn opt_in_requires_a_regular_marker_inside_the_plugin_directory() -> Result<()> {
    let root = tempfile::tempdir()?;
    let marker = root.path().join("plugin-data/handoff/enabled");
    assert!(!enabled(root.path()));
    fs::create_dir_all(&marker)?;
    assert!(!enabled(root.path()));
    fs::remove_dir(&marker)?;
    assert!(!enabled(root.path()));
    fs::write(&marker, "")?;
    assert!(enabled(root.path()));
    Ok(())
}

#[tokio::test]
async fn only_matching_terminal_receipts_settle_a_handoff() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), Default::default())).await?;
    let mut db = mercury_engine::db::open(dir.path())?;
    let tx = db.transaction()?;
    let route = Route::new(
        "offline",
        Room {
            kind: RoomKind::Direct,
            chat: "alice".into(),
            thread: None,
        },
        None,
    )?;
    insert_route(&tx, &route)?;
    let request = |args| command(&tx, "handoff.request", &args);
    let state = |args| command(&tx, "handoff.state", &args);
    let fail = |args| command(&tx, "handoff.fail", &args);
    let first = json!({"request_id":"one","text":"hello","route":route.id});
    let item = request(first.clone())?;
    assert_eq!(item["request_id"], "one");
    assert_eq!(item["route"], route.id);
    assert_eq!(item["state"], "pending");
    assert_eq!(request(first.clone())?, item);
    for field in ["request_id", "route", "text", "unexpected"] {
        let mut invalid = first.clone();
        invalid[field] = json!(" ");
        assert!(request(invalid).is_err(), "{field}");
    }
    let second = request(json!({"request_id":"two","text":"hello","route":route.id}))?;
    let page = |after| state(json!({"route":route.id,"after":after}));
    assert!(page(-1).is_err());
    assert_eq!(page(0)?["items"], json!([item, second]));
    assert_eq!(
        page(item["position"].as_i64().unwrap())?["items"],
        json!([second])
    );
    let report = json!({"request_id":"one","delivery_id":item["delivery_id"]});
    assert_eq!(fail(report.clone())?["applied"], false);
    assert!(fail(json!({"request_id":"two","delivery_id":item["delivery_id"]})).is_err());
    let record = |item: &Value, stage: &str| {
        tx.execute(
            "UPDATE messaging_deliveries SET stage=?1 WHERE id=?2",
            params![stage, item["delivery_id"].as_str().unwrap()],
        )
    };
    assert_eq!(record(&item, "rejected")?, 1);
    let rejected = fail(report.clone())?;
    assert_eq!(rejected["state"], "failed");
    assert_eq!(rejected["applied"], true);
    assert_eq!(fail(report)?["applied"], false);
    assert_eq!(record(&second, "sent")?, 1);
    let sent = fail(json!({"request_id":"two","delivery_id":second["delivery_id"]}))?;
    assert_eq!(sent["state"], "delivered");
    assert_eq!(sent["applied"], false);
    assert_eq!(state(json!({"request_id":"two"}))?["state"], "delivered");
    tx.commit()?;
    gateway.shutdown().await?;
    Ok(())
}
