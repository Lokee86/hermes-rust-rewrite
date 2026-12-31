use super::run_projection::tool_event;
use super::*;
use futures_util::{FutureExt, StreamExt};

#[tokio::test]
async fn live_run_stream_reads_each_delta_without_waiting_for_the_poll_timer() {
    let home = tempfile::tempdir().unwrap();
    let gateway = Gateway::start(GatewayConfig::new(home.path(), Config::default()))
        .await
        .unwrap();
    let shared = &gateway.shared;
    let chat = shared.library.create_session(None, Some("Stream")).unwrap();
    let session = shared.session(&chat.id).await.unwrap();
    let run = Run {
        session: chat.id,
        admission: "run-1".into(),
    };
    let queued = Run {
        session: run.session.clone(),
        admission: "run-2".into(),
    };
    {
        let mut view = lock(&session.view);
        for (index, (id, status)) in [(&run.admission, "started"), (&queued.admission, "queued")]
            .into_iter()
            .enumerate()
        {
            view.authority.receipts.push_back(
                serde_json::from_value(json!({
                    "id":id,"text":"question","attachments":[],"model":"fixture",
                    "options":{},"sequence":index+1,"generation":1,"status":status,"admitted_ns":1
                }))
                .unwrap(),
            );
        }
        view.running = true;
        view.current_admission = Some(run.admission.clone());
    }
    let mut headers = HeaderMap::new();
    headers.insert(header::HOST, shared.address.to_string().parse().unwrap());
    headers.insert(
        header::AUTHORIZATION,
        format!("Bearer {}", shared.token).parse().unwrap(),
    );
    let access = shared
        .auth
        .authorize(&shared.token, shared.address, &headers, shared.address)
        .unwrap();
    let response = watch(
        shared.clone(),
        access,
        run,
        headers,
        Watch {
            profile: None,
            cursor: None,
        },
    )
    .await
    .unwrap();
    let mut body = response.into_body().into_data_stream();
    for (offset, text) in ["first", "second"].into_iter().enumerate() {
        shared.emit(
            &session,
            "message.delta",
            json!({"text":text,"turn_id":"turn-1","segment":0,"offset":offset * 5}),
        );
        let frame = body
            .next()
            .now_or_never()
            .flatten()
            .expect("a published delta should be ready on the next body poll")
            .unwrap();
        let frame = std::str::from_utf8(&frame).unwrap();
        assert!(frame.contains("event: message.delta"), "{frame}");
        assert!(frame.contains(&format!("\"delta\":\"{text}\"")), "{frame}");
    }
    let (snapshot, changes) = queued.observed_snapshot(shared, 0, None).await.unwrap();
    assert_eq!(snapshot["receipt"]["status"], "queued");
    assert_eq!(snapshot["events"], json!([]));
    assert!(
        changes.is_none(),
        "a queued run must use periodic snapshots"
    );
    drop(body);
    {
        let mut view = lock(&session.view);
        view.running = false;
        view.current_admission = None;
    }
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn closed_run_subscription_is_dropped_without_a_spurious_wakeup() {
    let (sender, receiver) = tokio::sync::watch::channel(());
    let mut changes = Some(receiver);
    drop(sender);
    assert!(live_change(&mut changes).now_or_never().is_none());
    assert!(changes.is_none());
}

#[test]
fn public_tool_previews_hide_credentials_and_bound_utf8_without_losing_failure_status() {
    let protected = "private-test-credential";
    let data = format!("{protected}{}", "界".repeat(600));
    for result in [
        json!({"exit_code":1,"stderr":data}),
        json!(json!({"error":data}).to_string()),
        json!(format!("BLOCKED: {data}")),
        json!({"success":false,"output":data}),
    ] {
        let event = json!({"payload":{"result":result,"result_text":data}});
        let row = tool_event("tool.completed", &event, &[protected]);
        assert_eq!(row["error"], true);
        assert_eq!(row["preview"].as_str().unwrap().chars().count(), 500);
        assert!(!row.to_string().contains(protected));
        assert!(row.get("payload").is_none());
    }
    let event = json!({"payload":{"name":"terminal","args":{"key":protected},"result":{"error":false,"exit_code":0}}});
    assert!(
        !tool_event("tool.started", &event, &[protected])
            .to_string()
            .contains(protected)
    );
    assert_eq!(tool_event("tool.completed", &event, &[])["error"], false);
}
