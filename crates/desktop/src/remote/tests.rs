use super::*;

#[test]
fn plan_allowance_receives_a_fast_refusal_even_when_a_snapshot_overtakes_it() {
    let mut watermark = 9;
    let mut last_limit = watermark;
    assert_eq!(event_gap("session.plan_limit", None, &mut watermark, &mut last_limit), None);
    assert_eq!(event_gap("message.delta", None, &mut watermark, &mut last_limit), Some(false));
    assert_eq!((watermark, last_limit), (9, 9));
    assert_eq!(event_gap("message.start", Some(10), &mut watermark, &mut last_limit), Some(false));
    watermark = 12; // The snapshot requested on start has already seen the refusal and end.
    assert_eq!(event_gap("session.plan_limit", Some(11), &mut watermark, &mut last_limit), Some(false));
    assert_eq!(watermark, 12);
    assert_eq!(event_gap("session.plan_limit", Some(11), &mut watermark, &mut last_limit), None);
    assert_eq!(event_gap("message.delta", Some(12), &mut watermark, &mut last_limit), None);
    assert_eq!(event_gap("session.plan_limit", Some(14), &mut watermark, &mut last_limit), Some(true));
    assert_eq!((watermark, last_limit), (14, 14));
}

#[test]
fn only_plan_limits_bypass_the_snapshot_gap() {
    for gap in [false, true] {
        assert!(forward_event("session.plan_limit", gap));
        assert_eq!(forward_event("message.delta", gap), !gap);
        assert!(!forward_event("session.snapshot_required", gap));
    }
}

#[test]
fn remote_gateway_times_keep_fractional_creation_and_recent_activity() {
    use crate::{date_groups, session_order::SessionOrder};

    let active = chrono::DateTime::parse_from_rfc3339("2026-12-05T12:00:00.125Z").unwrap();
    for created in ["2026-12-05T12:00:00.125Z", "2026-11-01T12:00:00.375Z"] {
        let created = chrono::DateTime::parse_from_rfc3339(created).unwrap();
        // Match session.list's epoch_time serialization, including the JSON wire round trip.
        let wire = serde_json::to_vec(&json!({
            "id":"remote-chat", "session_id":"remote-chat", "title":"Remote chat",
            "started_at":created.timestamp_millis() as f64 / 1000.0,
            "last_active_at":active.timestamp_millis() as f64 / 1000.0,
            "message_count":2, "project_id":null, "audience":{"kind":"general"},
            "archived":false, "pinned":false,
        }))
        .unwrap();
        let row: Value = serde_json::from_slice(&wire).unwrap();
        let summary = remote_summary(Path::new("cache"), "gateway", &row).unwrap();
        assert_eq!(
            date_groups::millis(&summary.created_at),
            created.timestamp_millis()
        );
        assert_eq!(
            summary.last_active.as_deref(),
            Some("2026-12-05T12:00:00.125000000Z")
        );
        assert_eq!(
            date_groups::millis(SessionOrder::Updated.time(&summary).unwrap()),
            active.timestamp_millis()
        );
        assert_eq!(
            date_groups::millis(SessionOrder::Created.time(&summary).unwrap()),
            created.timestamp_millis()
        );
        assert_eq!(summary.updated_at, summary.last_active.as_deref().unwrap());
        let now = active.timestamp_millis() + 60_000;
        assert_eq!(
            now - date_groups::millis(summary.recency()),
            60_000,
            "the sidebar age follows the recent activity even for an older chat"
        );
    }
}

#[test]
fn stock_profile_names_are_single_safe_segments() {
    // The name is an RPC parameter now, so any naming scheme the gateway serves is fine:
    for name in ["a", "0", "staff-2_dev", "Staff", "team.alpha", &"a".repeat(64)] {
        assert!(valid_stock_profile(name), "{name}");
    }
    // ...and only a name that could address another directory, or none at all, is refused.
    for name in ["", ".", "..", " a", "a ", "a/b", "a\\b", "a\u{1}b", &"a".repeat(65)] {
        assert!(!valid_stock_profile(name), "{name}");
    }
}

#[test]
fn remote_creation_time_accepts_integer_float_and_legacy_dates() {
    use crate::date_groups;

    for (started_at, expected) in [
        (json!(1_796_472_000), 1_796_472_000_000),
        (json!(1_796_472_000.0), 1_796_472_000_000),
        (json!(1_796_472_000.125), 1_796_472_000_125),
        (json!("2026-12-05T23:00:00.125+11:00"), 1_796_472_000_125),
    ] {
        let row = json!({"id":"remote-chat", "started_at":started_at});
        let summary = remote_summary(Path::new("cache"), "gateway", &row).unwrap();
        assert_eq!(date_groups::millis(&summary.created_at), expected);
        assert_eq!(
            summary.last_active, None,
            "older gateways can omit activity"
        );
        assert_eq!(summary.updated_at, summary.created_at);
        assert_eq!(summary.recency(), summary.created_at);
    }
}

#[test]
fn remote_activity_prefers_the_canonical_field_and_accepts_legacy_dates() {
    use crate::date_groups;

    let mut row = json!({
        "id":"remote-chat", "started_at":1_796_472_000,
        "last_active_at":1_796_472_060.25,
        "last_active":"2026-12-05T23:00:30+11:00",
    });
    let summary = remote_summary(Path::new("cache"), "gateway", &row).unwrap();
    assert_eq!(date_groups::millis(summary.recency()), 1_796_472_060_250);
    row["last_active_at"] = Value::Null;
    let summary = remote_summary(Path::new("cache"), "gateway", &row).unwrap();
    assert_eq!(
        summary.last_active.as_deref(),
        Some("2026-12-05T12:00:30.000000000Z")
    );
    assert_eq!(date_groups::millis(summary.recency()), 1_796_472_030_000);
}

#[test]
fn stock_continuations_keep_one_visible_reply_and_preserve_a_real_stop() {
    let stop = json!({"role":"assistant","display_kind":"hidden","display_metadata":r#"{"interrupted":true}"#});
    let mut rows = vec![json!({"role":"user","content":"question"}), json!({"role":"assistant","content":"Checking"}), stop];
    let project = |rows: &[Value]| history(&json!({"messages":rows})).unwrap();
    assert_eq!(project(&rows).turns[0].status, Status::Interrupted);
    rows.push(json!({"role":"user","display_kind":"hidden","content":"Background heartbeat"}));
    assert_eq!(project(&rows).turns[0].status, Status::Interrupted);
    rows.push(json!({"role":"user","display_kind":"hidden","content":"Continue where you left off."}));
    rows.push(json!({"role":"assistant","content":"  "}));
    assert_eq!(project(&rows).turns[0].status, Status::Interrupted);
    rows.pop();

    let tool_start = json!({"role":"assistant","tool_calls":[{
        "id":"lookup","function":{"name":"search","arguments":"{}"}
    }]});
    rows.push(tool_start);
    assert_eq!(project(&rows).turns[0].status, Status::Complete);
    rows.pop();

    rows.push(json!({"role":"assistant","content":"Answer"}));
    let continued = project(&rows);
    assert_eq!(continued.turns.len(), 1);
    assert_eq!(continued.turns[0].entries.len(), 2);
    assert_eq!(continued.turns[0].status, Status::Complete);
    rows.push(json!({"role":"assistant","content":"Stopped midway","display_metadata":{"interrupted":true}}));
    rows.push(json!({"role":"tool","display_kind":"hidden","content":"Internal result"}));
    rows.push(json!({"role":"user","content":"Next question"}));
    let stopped = project(&rows);
    assert_eq!(stopped.turns[0].status, Status::Interrupted);
    assert_eq!(stopped.turns[0].entries.len(), 3);
    assert_eq!(stopped.turns[1].prompt, "Next question");
}

#[test]
fn a_hidden_prompt_starts_its_own_turn_unless_it_nudges_or_continues_a_stop() {
    assert!(starts_hidden_turn("[Heartbeat] check the queue", false), "a heartbeat after a live reply opens its own turn");
    assert!(!starts_hidden_turn("[Heartbeat] check the queue", true), "a heartbeat behind a stopped reply continues it");
    assert!(!starts_hidden_turn("[System: the reply was cut off; continue.]", false), "a recovery nudge never opens a boundary");
    assert!(!starts_hidden_turn("   [System: continue.]", true), "leading space still marks a nudge");
    assert!(starts_hidden_turn("  [Heartbeat]", false), "leading space does not make a heartbeat a nudge");
}

#[test]
fn a_hidden_heartbeat_after_a_completed_answer_keeps_the_answer_on_its_own_turn() {
    let heartbeat = "[Heartbeat] Check the queue.";
    let snap = json!({"running": true, "messages": [
        {"role": "user", "text": "compare the two options"},
        {"role": "assistant", "text": "ORIGINAL ANSWER", "display_metadata": {"submission_id": "a1"}},
        {"role": "user", "text": heartbeat, "display_kind": "hidden", "display_metadata": {"submission_id": "h1"}}
    ], "inflight": {"user": heartbeat, "display_kind": "hidden", "assistant": "", "display_metadata": {"submission_id": "h1"}}});
    let history = history(&snap).unwrap();
    assert_eq!(history.turns.len(), 2, "the heartbeat is its own turn, not appended to the answer");
    assert_eq!(history.turns[0].prompt, "compare the two options");
    assert_eq!(history.turns[0].status, Status::Complete, "the earlier answer keeps its status");
    assert!(history.turns[0].entries.iter().any(|entry| matches!(entry, Entry::Assistant { text, .. } if text == "ORIGINAL ANSWER")), "the earlier answer keeps its text");
    assert_eq!(history.turns[1].prompt, "", "the hidden prompt stays private");
    assert!(!history.turns[1].entries.iter().any(|entry| matches!(entry, Entry::User { .. })), "no phantom user message");
    assert_eq!(history.turns[1].status, Status::Running, "the running flag lands on the heartbeat, not the answer");
}

#[test]
fn a_recovery_nudge_after_a_hidden_prompt_keeps_the_boundary_without_a_user_row() {
    let snap = json!({"running": false, "messages": [
        {"role": "user", "text": "compare the two options"},
        {"role": "assistant", "text": "ORIGINAL ANSWER"},
        {"role": "user", "text": "[Heartbeat] Check the queue.", "display_kind": "hidden"},
        {"role": "user", "text": "[System: the reply was cut off; continue.]", "display_kind": "hidden"},
        {"role": "assistant", "text": "LATER REPLY"}
    ]});
    let history = history(&snap).unwrap();
    assert_eq!(history.turns.len(), 2, "the heartbeat opens one turn; the nudge opens none");
    assert_eq!(history.turns[1].prompt, "", "the heartbeat prompt stays private");
    assert!(history.turns.iter().flat_map(|turn| &turn.entries).all(|entry| !matches!(entry, Entry::User { .. })), "no phantom user message");
    assert!(history.turns[1].entries.iter().any(|entry| matches!(entry, Entry::Assistant { text, .. } if text == "LATER REPLY")), "the heartbeat's reply groups into its turn");
}

#[test]
fn a_completed_heartbeat_keeps_the_older_reply_complete_and_rebuilds_once() {
    let snap = json!({"running": false, "latest_outcome": {"status": "complete"}, "messages": [
        {"role": "user", "text": "compare the two options"},
        {"role": "assistant", "text": "ORIGINAL ANSWER"},
        {"role": "user", "text": "[Heartbeat] Check the queue.", "display_kind": "hidden"},
        {"role": "assistant", "text": "LATER REPLY"}
    ]});
    let first = history(&snap).unwrap();
    assert_eq!(first, history(&snap).unwrap(), "a refresh rebuilds the same transcript; the new output appears once");
    assert_eq!(first.turns.len(), 2);
    assert_eq!(first.turns[0].status, Status::Complete, "the older reply stays complete");
    assert_eq!(first.turns[1].status, Status::Complete, "the heartbeat's outcome lands on its own turn");
}

#[test]
fn a_refresh_keeps_the_streamed_prefix_of_a_live_hidden_heartbeat() {
    let heartbeat = "[Heartbeat] Check the queue.";
    let snap = json!({"running": true, "messages": [
        {"role": "user", "text": "compare the two options"},
        {"role": "assistant", "text": "ORIGINAL ANSWER"},
        {"role": "user", "text": heartbeat, "display_kind": "hidden", "display_metadata": {"submission_id": "h1"}}
    ], "inflight": {"user": heartbeat, "display_kind": "hidden", "assistant": "Che", "display_metadata": {"submission_id": "h1"}}});
    let history = history(&snap).unwrap();
    assert_eq!(history.turns.len(), 2, "the heartbeat keeps its own turn");
    assert_eq!(history.turns[0].status, Status::Complete, "the answer keeps its status");
    assert!(history.turns[1].entries.iter().any(|entry| matches!(entry, Entry::Assistant { text, .. } if text == "Che")), "the already-streamed prefix is reconciled into the heartbeat turn");
    assert_eq!(history.turns[1].prompt, "", "the hidden prompt stays private");
    assert_eq!(history.turns[1].status, Status::Running, "the running flag lands on the heartbeat");
}

#[test]
fn a_live_hidden_heartbeat_without_its_saved_row_gets_a_promptless_target() {
    let heartbeat = "[Heartbeat] Check the queue.";
    let snap = json!({"running": true, "messages": [
        {"role": "user", "text": "compare the two options"},
        {"role": "assistant", "text": "ORIGINAL ANSWER"}
    ], "inflight": {"user": heartbeat, "display_kind": "hidden", "assistant": "Che", "display_metadata": {"submission_id": "h1"}}});
    let history = history(&snap).unwrap();
    assert_eq!(history.turns.len(), 2, "the live heartbeat gets its own target");
    assert_eq!(history.turns[0].status, Status::Complete, "the prior answer is not marked Running");
    assert_eq!(history.turns[1].prompt, "", "the live target is promptless");
    assert!(!history.turns[1].entries.iter().any(|entry| matches!(entry, Entry::User { .. })), "no phantom user message");
    assert!(history.turns[1].entries.iter().any(|entry| matches!(entry, Entry::Assistant { text, .. } if text == "Che")), "the partial text is reconciled");
    assert_eq!(history.turns[1].status, Status::Running);
}

#[test]
fn a_second_live_heartbeat_without_ids_does_not_reuse_the_first_completed_turn() {
    let snap = json!({"running": true, "messages": [
        {"role": "user", "text": "compare the two options"},
        {"role": "assistant", "text": "ORIGINAL ANSWER"},
        {"role": "user", "text": "[Heartbeat] Check the queue.", "display_kind": "hidden"},
        {"role": "assistant", "text": "HEARTBEAT RESULT"}
    ], "inflight": {"user": "[Heartbeat] Recheck the queue.", "display_kind": "hidden", "assistant": "Che"}});
    let history = history(&snap).unwrap();
    assert_eq!(history.turns.len(), 3, "the second heartbeat gets its own turn instead of reusing the first");
    assert_eq!(history.turns[1].status, Status::Complete, "the first heartbeat stays complete");
    assert!(history.turns[1].entries.iter().any(|entry| matches!(entry, Entry::Assistant { text, .. } if text == "HEARTBEAT RESULT")), "the first heartbeat keeps its answer");
    assert_eq!(history.turns[2].prompt, "", "the second heartbeat's live target is promptless");
    assert!(history.turns[2].entries.iter().any(|entry| matches!(entry, Entry::Assistant { text, .. } if text == "Che")), "the second heartbeat's prefix is reconciled");
    assert_eq!(history.turns[2].status, Status::Running);
}

#[test]
fn a_live_heartbeat_without_ids_still_matches_an_unanswered_saved_row() {
    let heartbeat = "[Heartbeat] Check the queue.";
    let snap = json!({"running": true, "messages": [
        {"role": "user", "text": "compare the two options"},
        {"role": "assistant", "text": "ORIGINAL ANSWER"},
        {"role": "user", "text": heartbeat, "display_kind": "hidden"}
    ], "inflight": {"user": heartbeat, "display_kind": "hidden", "assistant": "Che"}});
    let history = history(&snap).unwrap();
    assert_eq!(history.turns.len(), 2, "the unfinished saved heartbeat row is still the live target");
    assert!(history.turns[1].entries.iter().any(|entry| matches!(entry, Entry::Assistant { text, .. } if text == "Che")), "the streamed prefix reconciles into it");
    assert_eq!(history.turns[1].prompt, "", "the hidden prompt stays private");
}

#[test]
fn a_stored_session_without_a_title_reads_as_the_composer_placeholder() {
    let root = tempfile::tempdir().unwrap();
    let title = |row: Value| remote_summary(root.path(), "view", &row).unwrap().title;
    assert_eq!(title(json!({"id":"a","title":""})), "New chat", "an empty stored title is not a blank row");
    assert_eq!(title(json!({"id":"b","title":"   "})), "New chat");
    assert_eq!(title(json!({"id":"c"})), "New chat");
    assert_eq!(title(json!({"id":"d","title":"Real chat"})), "Real chat");
}

#[test]
fn a_remote_row_keeps_the_gateway_pin() {
    let root = tempfile::tempdir().unwrap();
    let row = |pinned| remote_summary(root.path(), "view", &json!({"id":"a","pinned":pinned})).unwrap().pinned;
    assert!(row(json!(true)));
    assert!(!row(json!(false)));
    assert!(!remote_summary(root.path(), "view", &json!({"id":"a"})).unwrap().pinned, "an older gateway sends no flag");
}
#[tokio::test]
async fn stock_profiles_share_the_dashboard_login_and_use_distinct_session_ids() {
    use axum::{
        Json, Router,
        extract::{WebSocketUpgrade, ws::Message as WsMessage},
        http::HeaderMap,
        routing::{get, post},
    };

    async fn ticket(headers: HeaderMap) -> Json<Value> {
        assert_eq!(headers["authorization"], "Bearer stock-fixture");
        Json(json!({"ticket":"profile-fixture"}))
    }

    let router = Router::new()
        .route("/api/auth/ws-ticket", post(ticket))
        .route("/p/worker/api/auth/ws-ticket", post(ticket))
        .route("/api/profiles", get(|headers: HeaderMap| async move {
            assert_eq!(headers["authorization"], "Bearer stock-fixture");
            // A host serves any number of profiles; three here, one of them invalid.
            Json(json!({"profiles":[
                {"name":"default","model":null},
                {"name":"worker","model":"fixture-model"},
                {"name":"../other"},
            ]}))
        }))
        // The dashboard authorizes the whole host: one root socket serves every profile, and
        // the frame's `profile` parameter picks the sibling (a `/p/<name>` mount is a
        // cookie-only page a bearer client cannot open).
        .route("/api/ws", get(|ws: WebSocketUpgrade| async move {
            ws.protocols(["hermes-gateway-v1"]).on_upgrade(|mut socket| async move {
                let mut unkeyed_attempts = 0;
                while let Some(Ok(WsMessage::Text(text))) = socket.recv().await {
                    let request: Value = serde_json::from_str(&text).unwrap();
                    let mut params = request["params"].clone();
                    let profile = params.as_object_mut().and_then(|object| object.remove("profile"));
                    assert_eq!(profile.as_ref().and_then(Value::as_str), Some("worker"),
                        "the shared socket selects the profile by parameter");
                    let params = &params;
                    let outcome = match request["method"].as_str().unwrap() {
                        "session.list" => {
                            assert_eq!(params, &json!({"scope":"stored","limit":10,"picker":true}));
                            json!({"sessions":[{"id":"saved-old","title":"Saved chat"}]})
                        }
                        "session.create" => {
                            match params["title"].as_str().unwrap() {
                                "New chat" => {
                                    assert_eq!(params, &json!({"title":"New chat","source":"gui","request_id":"creation"}));
                                    json!({"stored_session_id":"saved-new","session_id":"live-new"})
                                }
                                "Legacy" if params.get("request_id").is_some() => {
                                    let reply = json!({"jsonrpc":"2.0","id":request["id"],"error":{
                                        "code":-32602,"message":"invalid params for session.create: request_id"
                                    }});
                                    socket.send(WsMessage::Text(reply.to_string().into())).await.unwrap();
                                    continue;
                                }
                                "Legacy" if params.get("idempotency_key").is_some() => {
                                    let reply = json!({"jsonrpc":"2.0","id":request["id"],"error":{
                                        "code":-32602,"message":"Unknown parameter idempotency_key"
                                    }});
                                    socket.send(WsMessage::Text(reply.to_string().into())).await.unwrap();
                                    continue;
                                }
                                "Legacy" => json!({"stored_session_id":"saved-legacy","session_id":"live-legacy"}),
                                "Rejected" | "Unkeyed" | "Unavailable" => {
                                    let (code, message) = match params["title"].as_str().unwrap() {
                                        "Rejected" if params.get("idempotency_key").is_some() =>
                                            (-32602, "bad title"),
                                        "Unavailable" if params.get("idempotency_key").is_some() =>
                                            (4001, "idempotency_key service unavailable"),
                                        "Rejected" | "Unavailable" => (4001, "unexpected retry"),
                                        _ => {
                                            unkeyed_attempts += 1;
                                            (-32602, if unkeyed_attempts == 1 {
                                                "idempotency_key requires a newer gateway"
                                            } else {
                                                "unexpected retry"
                                            })
                                        }
                                    };
                                    let reply = json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":code,"message":message}});
                                    socket.send(WsMessage::Text(reply.to_string().into())).await.unwrap();
                                    continue;
                                }
                                title => panic!("unexpected creation title {title}"),
                            }
                        }
                        "session.history" => {
                            let message = if params.get("idempotency_key").is_some() {
                                "idempotency_key is only for creation"
                            } else {
                                "unexpected retry"
                            };
                            let reply = json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":-32602,"message":message}});
                            socket.send(WsMessage::Text(reply.to_string().into())).await.unwrap();
                            continue;
                        }
                        "session.activate" => {
                            match params["session_id"].as_str() {
                                Some("live-new") => json!({"stored_session_id":"saved-new","session_id":"live-new","messages":[]}),
                                Some("live-old") => json!({"stored_session_id":"saved-old","session_id":"live-old","messages":[]}),
                                session => panic!("unexpected activation: {session:?}"),
                            }
                        }
                        "session.resume" => {
                            // The canonical gateway resumes by stored id and serves no
                            // `session.activate`; this fixture answers both the same way.
                            match params["session_id"].as_str() {
                                Some("saved-old") => json!({"stored_session_id":"saved-old","session_id":"live-old","messages":[]}),
                                Some("saved-new") => json!({"stored_session_id":"saved-new","session_id":"live-new","messages":[]}),
                                session => panic!("unexpected resume: {session:?}"),
                            }
                        }
                        "prompt.submit" => {
                            // The canonical handler refuses an admission with no idempotency key, so the
                            // shape carries exactly one - the caller's own, or the one minted for it.
                            assert_eq!(params.as_object().map(|input| input.len()), Some(3), "{params}");
                            assert_eq!(params["session_id"], "live-old");
                            assert_eq!(params["text"], "Hello");
                            assert!(!params["submission_id"].as_str().unwrap_or_default().is_empty(), "{params}");
                            json!({"status":"streaming"})
                        }
                        "approval.respond" => {
                            // A canonical decision is named by `prompt_id` and fenced by its generation.
                            assert_eq!(params, &json!({"session_id":"live-old","choice":"once",
                                "prompt_id":"ui","execution_generation":3}));
                            json!({"ok":true})
                        }
                        method => panic!("unexpected method {method}"),
                    };
                    let reply = json!({"jsonrpc":"2.0","id":request["id"],"result":outcome});
                    if socket.send(WsMessage::Text(reply.to_string().into())).await.is_err() { break; }
                }
            })
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let root = tempfile::tempdir().unwrap();
    super::super::gateway_oauth::save_stock_fixture_login(root.path(), &base);
    let route = Route::remote(root.path(), &base, "").unwrap();
    assert!(route.is_stock());
    assert!(route.clone().for_stock_profile("../other").is_err());
    let dashboard = Connection::new(root.path().to_owned(), route.clone(), Config::default());
    let profiles = dashboard.stock_profiles().await.unwrap();
    assert_eq!(profiles.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(), ["default", "worker"]);

    let worker = route.clone().for_stock_profile("worker").unwrap();
    assert_eq!(worker.auth_origin(), Some(base.as_str()));
    assert_ne!(route.view_key(), worker.view_key());
    assert!(worker.clone().for_stock_profile("default").unwrap() == route);

    let polling = Connection::new(root.path().to_owned(), worker.clone(), Config::default());
    // New Chat may be the first RPC, before listing has selected the polling dialect.
    let legacy = polling.request("session.create", json!({"title":"Legacy","request_id":"legacy-key"})).await.unwrap();
    assert_eq!(legacy["stored_session_id"], "saved-legacy");
    assert!(polling.legacy.load(Ordering::SeqCst));
    assert_eq!(polling.request("session.create", json!({"title":"Legacy","request_id":"next-key"}))
        .await.unwrap()["stored_session_id"], "saved-legacy");
    let bad = polling.request("session.create", json!({"title":"Rejected","request_id":"invalid"})).await.unwrap_err();
    assert!(bad.contains("bad title"), "{bad}");
    let unavailable = polling.request("session.create", json!({"title":"Unavailable","request_id":"unavailable"}))
        .await.unwrap_err();
    assert!(unavailable.contains("idempotency_key service unavailable"), "{unavailable}");
    let unkeyed = polling.request("session.create", json!({"title":"Unkeyed"})).await.unwrap_err();
    assert!(unkeyed.contains("idempotency_key requires a newer gateway"), "{unkeyed}");
    let history = polling.request("session.history", json!({"session_id":"saved-old","idempotency_key":"fixture"}))
        .await.unwrap_err();
    assert!(history.contains("idempotency_key is only for creation"), "{history}");
    polling.close();

    let worker = Connection::new(root.path().to_owned(), worker, Config::default());
    let list = worker.request("session.list", json!({"scope":"stored","archive":"active","query":"","limit":10})).await.unwrap();
    assert_eq!(list["sessions"][0]["id"], "saved-old");
    let created = worker.request("session.create", json!({"title":"New chat","source":"gui","request_id":"creation"})).await.unwrap();
    assert_eq!(created["stored_session_id"], "saved-new");
    assert_eq!(worker.resume("saved-new", true).await.unwrap()["session_id"], "live-new");
    assert_eq!(worker.resume("saved-old", true).await.unwrap()["session_id"], "live-old");
    assert_eq!(worker.stock_runtime("saved-old", true).as_deref(), Some("live-old"));
    let submitted = worker.request("prompt.submit", json!({
        "session_id":"saved-old","text":"Hello","submission_id":"send","client_model":"fixture"
    })).await.unwrap();
    assert_eq!(submitted["status"], "streaming");
    let approval = worker.request("approval.respond", json!({
        "session_id":"saved-old","choice":"once","prompt_id":"ui","execution_generation":3
    })).await.unwrap();
    assert_eq!(approval["ok"], true);
    worker.stock_sessions.lock().unwrap().get_mut("saved-old").unwrap().attached = false;
    assert!(worker.stock_runtime("saved-old", true).is_none());
    assert_eq!(worker.stock_runtime("saved-old", false).as_deref(), Some("live-old"));
    let attached = worker.request("prompt.submit", json!({"session_id":"saved-old","text":"Hello"})).await.unwrap();
    assert_eq!(attached["status"], "streaming");
    assert_eq!(worker.stock_runtime("saved-old", true).as_deref(), Some("live-old"));
    worker.close();
    dashboard.close();
    server.abort();
}

#[tokio::test]
async fn each_stock_dialect_gets_the_payload_its_contract_declares() {
    let root = tempfile::tempdir().unwrap();
    let origin = "http://127.0.0.1:1".to_owned();
    let conn = Connection::new(root.path().to_owned(), Route::Remote {
        profile: None,
        origin: origin.clone(), stock_base: Some(origin), token: "fixture".into(),
        binding: "fixture".into(), tls_ca: None, tls_pin: None,
    }, Config::default());
    let list = || json!({"scope":"stored","query":"","archive":"active","limit":1000});
    // The canonical gateway (`hermes-gateway-v1`) refuses `archive`, caps `limit` at 200 and
    // treats an empty `query` as invalid; archived rows come back with the page.
    let mut canonical = list();
    conn.prepare_stock_request("session.list", &mut canonical).await.unwrap();
    assert_eq!(canonical, json!({"scope":"stored","limit":200,"picker":true}),
        "the picker fields are what the sidebar groups by folder");
    let mut search = json!({"scope":"stored","query":"  inbox  ","limit":5000});
    conn.prepare_stock_request("session.list", &mut search).await.unwrap();
    assert_eq!(search, json!({"scope":"stored","limit":200,"query":"inbox","picker":true}));
    let mut continued = json!({"scope":"stored","query":"  inbox  ","limit":40,"cursor":"opaque+/"});
    conn.prepare_stock_request("session.list", &mut continued).await.unwrap();
    assert_eq!(continued, json!({"scope":"stored","limit":40,"query":"inbox","picker":true,"cursor":"opaque+/"}));
    let mut titled = json!({"scope":"stored","title":"Saved chat","limit":10});
    conn.prepare_stock_request("session.list", &mut titled).await.unwrap();
    assert_eq!(titled, json!({"title":"Saved chat","limit":10}), "a title lookup takes no scope");
    // A creation is keyed by `request_id`, and only the polling dialect renames it.
    let mut created = json!({"title":"New chat","source":"gui","request_id":"r","project_id":"p","generation_options":{}});
    conn.prepare_stock_request("session.create", &mut created).await.unwrap();
    assert_eq!(created, json!({"title":"New chat","source":"gui","request_id":"r","project_id":"p"}));
    // A canonical admission must carry its idempotency key: the handler refuses a submit that has
    // none with a bare `invalid_params`, even though the contract marks the key optional.
    conn.remember_stock_session("saved", &json!({"session_id":"live"})).unwrap();
    let mut submit = json!({"session_id":"saved","text":"Hello","submission_id":"send","client_model":"fixture"});
    conn.prepare_stock_request("prompt.submit", &mut submit).await.unwrap();
    assert_eq!(submit, json!({"session_id":"live","text":"Hello","submission_id":"send"}));
    let mut upload = json!({"session_id":"saved","content_base64":"Zml4dHVyZQ==","filename":"image.png"});
    conn.prepare_stock_request("image.attach_bytes", &mut upload).await.unwrap();
    assert_eq!(upload, json!({"session_id":"live","content_base64":"Zml4dHVyZQ==","filename":"image.png"}));
    let mut reasoning = json!({"session_id":"saved","key":"show_reasoning","value":"1"});
    conn.prepare_stock_request("config.set", &mut reasoning).await.unwrap();
    assert_eq!(reasoning, json!({"session_id":"live","key":"show_reasoning","value":"1"}));

    let mut polling = json!({"session_id":"saved","key":"show_reasoning","value":"1"});
    let original = polling.clone();
    conn.prepare_stock_request_for("config.set", &mut polling, true).await.unwrap();
    assert_eq!(polling, original);

    let mut preferences = json!({"key":"theme","value":"dark"});
    let original = preferences.clone();
    conn.prepare_stock_request_for("config.set", &mut preferences, false).await.unwrap();
    assert_eq!(preferences, original);
    assert!(conn.uses_canonical_stock());
    // A staged image rides the admission as {path, mime}; the polling contract declares no such key.
    let mut images = json!({"session_id":"saved","text":"Hello","submission_id":"send",
        "attachments":[{"path":"/srv/images/upload-1.png","mime":"image/png"}]});
    conn.prepare_stock_request("prompt.submit", &mut images).await.unwrap();
    assert_eq!(images["attachments"][0]["mime"], "image/png");
    let mut unkeyed = json!({"session_id":"saved","text":"Hello"});
    conn.prepare_stock_request("prompt.submit", &mut unkeyed).await.unwrap();
    assert_eq!(unkeyed["session_id"], "live");
    assert!(unkeyed["submission_id"].as_str().is_some_and(|key| key.starts_with("mercury-")),
        "a canonical admission mints the key its handler requires");
    // A decision names its prompt and carries the generation that fences it.
    let mut decision = json!({"session_id":"saved","prompt_id":"ui","request_id":"ui","execution_generation":3,"choice":"once"});
    conn.prepare_stock_request("approval.respond", &mut decision).await.unwrap();
    assert_eq!(decision, json!({"session_id":"live","prompt_id":"ui","execution_generation":3,"choice":"once"}));
    let mut stop = json!({"session_id":"saved","execution_generation":3});
    conn.prepare_stock_request("session.interrupt", &mut stop).await.unwrap();
    assert_eq!(stop, json!({"session_id":"live","execution_generation":3}));
    // The older polling contract: no `scope`/`query`, `idempotency_key`, no project.
    conn.legacy.store(true, Ordering::SeqCst);
    assert!(!conn.uses_canonical_stock());
    let mut polling = list();
    conn.prepare_stock_request("session.list", &mut polling).await.unwrap();
    assert_eq!(polling, json!({"limit":1000}), "the polling dialect has no picker and pages to 1,000");
    assert!(conn.prepare_stock_request("session.list", &mut continued).await.is_err(),
        "a resumed read must not silently replay the first page");
    let mut legacy = json!({"title":"New chat","source":"gui","request_id":"r","project_id":"p"});
    conn.prepare_stock_request("session.create", &mut legacy).await.unwrap();
    assert_eq!(legacy, json!({"title":"New chat","source":"gui","idempotency_key":"r"}));
    // The polling contract declares none of the canonical admission keys: it refuses the
    // idempotency key, names a prompt `request_id`, and takes no execution generation.
    let mut polling_submit = json!({"session_id":"saved","text":"Hello","submission_id":"send"});
    conn.prepare_stock_request("prompt.submit", &mut polling_submit).await.unwrap();
    assert_eq!(polling_submit, json!({"session_id":"live","text":"Hello"}));
    let mut polling_images = json!({"session_id":"saved","text":"Hello",
        "attachments":[{"path":"/srv/images/upload-1.png","mime":"image/png"}]});
    conn.prepare_stock_request("prompt.submit", &mut polling_images).await.unwrap();
    assert!(polling_images.get("attachments").is_none(), "the polling contract declares no attachments");

    let mut polling_decision = json!({"session_id":"saved","prompt_id":"ui","request_id":"ui","execution_generation":3,"choice":"once"});
    conn.prepare_stock_request("approval.respond", &mut polling_decision).await.unwrap();
    assert_eq!(polling_decision, json!({"session_id":"live","request_id":"ui","choice":"once"}));
    let mut polling_stop = json!({"session_id":"saved","execution_generation":3});
    conn.prepare_stock_request("session.interrupt", &mut polling_stop).await.unwrap();
    assert_eq!(polling_stop, json!({"session_id":"live"}));
}

#[test]
fn only_a_parameter_contract_refusal_is_read_as_a_stock_gateway() {
    let rpc = |message: &str| ClientError::Rpc { code: Some(4001), message: message.into(), data: Value::Null };
    // Each spelling the two stock dialects use, on its own, must be enough.
    assert!(stock_refusal(&rpc("invalid_params")));
    assert!(stock_refusal(&rpc("invalid params for session.list: scope is unknown")));
    assert!(stock_refusal(&rpc("scope: Extra inputs are not permitted")));
    assert!(!stock_refusal(&rpc("session scope is not available on this gateway")));
    assert!(!stock_refusal(&ClientError::Timeout));
}

#[test]
fn a_refusal_message_names_the_keys_the_gateway_refused() {
    let refused = |data: Value| ClientError::Rpc { code: Some(4001), message: "invalid_params".into(), data };
    assert_eq!(describe_error("session.list", &refused(json!({"fields":["archive"]}))),
        "session.list: invalid_params [fields: [\"archive\"]]");
    assert!(describe_error("session.list", &refused(json!({"field":"query"}))).contains("[field: query]"));
    assert!(describe_error("prompt.submit", &refused(json!({"detail":"queued is not a boolean"})))
        .contains("[detail: queued is not a boolean]"));
    assert_eq!(describe_error("session.list", &refused(json!({"reason":"invalid_params"}))),
        "session.list: invalid_params", "a bare reason adds nothing to the message");
    let mut diagnostics = Vec::new();
    let private = refused(json!({"detail":"private content"}));
    assert!(request_notice("session.list", &private, &mut diagnostics).contains("private content"));
    assert!(diagnostics.is_empty());
}

#[test]
fn transport_notices_keep_wire_details_in_local_diagnostics() {
    for (failure, expected) in [
        (ClientError::Timeout, "The gateway did not respond in time. Check whether the request went through before trying again."),
        (ClientError::NotConnected, "Gateway disconnected"),
        (ClientError::Unauthorized, "The gateway session expired. Sign in again in Settings › Gateways."),
        (ClientError::Cancelled, "The request was cancelled."),
        (ClientError::Transport("invalid gateway origin"), "invalid gateway origin"),
    ] {
        let mut diagnostics = Vec::new();
        assert_eq!(request_notice("session.list", &failure, &mut diagnostics), expected);
        assert_eq!(String::from_utf8(diagnostics).unwrap(), format!("session.list: {failure}\n"));
    }
    for language in [crate::i18n::Language::Simplified, crate::i18n::Language::Traditional] {
        crate::i18n::activate(Some(language));
        let message = describe_error("prompt.submit", &ClientError::Timeout);
        assert!(!message.is_ascii() && !message.contains("prompt.submit"));
    }
    crate::i18n::activate(None);
}

#[tokio::test]
async fn every_profile_bound_call_names_its_profile() {
    let root = tempfile::tempdir().unwrap();
    let origin = "https://stock.example".to_owned();
    let conn = Connection::new(root.path().to_owned(), Route::Remote {
        profile: Some("worker".into()), origin: origin.clone(), stock_base: Some(origin),
        token: "fixture".into(), binding: "fixture".into(), tls_ca: None, tls_pin: None,
    }, Config::default());
    for method in ["session.list", "session.create", "session.resume", "prompt.submit",
        "approval.respond", "session.interrupt", "session.title", "file.attach", "session.history",
        "groups.list", "groups.open", "groups.create", "groups.update", "groups.delete",
        "bots.list", "bots.open"] {
        let mut params = json!({"session_id":"s"});
        conn.address_profile(method, &mut params);
        assert_eq!(params["profile"], "worker", "{method} must name its profile");
    }
    for method in ["session.mutate", "session.context.refresh", "groups.list_all"] {
        let mut params = json!({"session_id":"s"});
        conn.address_profile(method, &mut params);
        assert!(params.get("profile").is_none(), "{method} does not declare profile");
    }
}

#[test]
fn a_profile_less_route_keeps_the_view_key_it_wrote_before_profiles_existed() {
    let route = |profile: Option<&str>| Route::Remote {
        origin: "https://host".into(), stock_base: None, profile: profile.map(str::to_owned),
        token: "t".into(), binding: "b".into(), tls_ca: None, tls_pin: None,
    };
    assert_eq!(route(None).view_key().unwrap(), format!("{}:{}:{}", 12, "https://host", "b"),
        "an existing gateway-views directory keeps its name");
    assert_eq!(route(Some("worker")).view_key().unwrap(), format!("{}:{}:{}:worker", 12, "https://host", "b"));
    assert_eq!(route(Some("worker")).profile(), Some("worker"));
    assert_eq!(route(None).profile(), None);
}

#[tokio::test]
async fn the_polling_dialect_keeps_the_sidebars_wide_history_window() {
    let root = tempfile::tempdir().unwrap();
    let origin = "https://stock.example".to_owned();
    let conn = Connection::new(root.path().to_owned(), Route::Remote {
        profile: None, origin: origin.clone(), stock_base: Some(origin),
        token: "fixture".into(), binding: "fixture".into(), tls_ca: None, tls_pin: None,
    }, Config::default());

    let mut polling = json!({"scope":"stored","limit":1000,"query":""});
    conn.prepare_stock_request_for("session.list", &mut polling, true).await.unwrap();
    assert_eq!(polling, json!({"limit":1000}), "the polling handler pages to 1,000");
    let mut canonical = json!({"scope":"stored","limit":1000,"query":""});
    conn.prepare_stock_request_for("session.list", &mut canonical, false).await.unwrap();
    assert_eq!(canonical, json!({"scope":"stored","limit":200,"picker":true}), "the canonical page caps at 200");
}

#[tokio::test]
async fn building_the_other_shape_does_not_commit_the_connection_to_it() {
    let root = tempfile::tempdir().unwrap();
    let origin = "https://stock.example".to_owned();
    let conn = Connection::new(root.path().to_owned(), Route::Remote {
        profile: None, origin: origin.clone(), stock_base: Some(origin),
        token: "fixture".into(), binding: "fixture".into(), tls_ca: None, tls_pin: None,
    }, Config::default());

    let mut probe = json!({"scope":"stored","limit":10,"query":"x"});
    conn.prepare_stock_request_for("session.list", &mut probe, true).await.unwrap();
    assert!(!conn.legacy.load(Ordering::SeqCst), "a payload built for a probe latches nothing");
    let mut next = json!({"scope":"stored","limit":10,"query":"x"});
    conn.prepare_stock_request("session.list", &mut next).await.unwrap();
    assert_eq!(next, json!({"scope":"stored","limit":10,"picker":true,"query":"x"}),
        "the next canonical listing is intact");
}

#[test]
fn an_activation_the_backend_cannot_serve_still_resumes() {
    let rpc = |code: Option<i64>, data: Value| ClientError::Rpc { code, message: "refused".into(), data };
    assert!(activation_is_recoverable(&rpc(Some(-32601), Value::Null)), "no such method here");
    assert!(activation_is_recoverable(&rpc(Some(4001), json!({"reason":"not_found"}))), "a stale runtime id");
    assert!(!activation_is_recoverable(&rpc(Some(4003), json!({"reason":"permission_denied"}))),
        "a refusal has to surface");
    assert!(!activation_is_recoverable(&ClientError::Timeout));
}

#[test]
fn a_backend_that_lacks_a_method_says_so_by_code_or_by_message() {
    let rpc = |code: Option<i64>, message: &str| ClientError::Rpc { code, message: message.into(), data: Value::Null };
    assert!(unknown_method(&rpc(Some(-32601), "no such method")), "the JSON-RPC code alone");
    assert!(unknown_method(&rpc(Some(4001), "unknown method: session.activate - not available on this Mercury backend")),
        "this backend's own wording alone");
    assert!(!unknown_method(&rpc(Some(4007), "session not found")));
    assert!(!unknown_method(&ClientError::Timeout));
}

#[tokio::test]
async fn a_remote_that_refuses_the_mercury_shape_replays_as_stock_and_keeps_it() {
    use axum::{
        Json, Router,
        extract::{State, WebSocketUpgrade, ws::Message as WsMessage},
        http::HeaderMap,
        routing::{get, post},
    };
    use std::sync::atomic::AtomicUsize;

    async fn ticket(headers: HeaderMap) -> Json<Value> {
        assert_eq!(headers["authorization"], "Bearer pasted-token");
        Json(json!({"ticket":"dialect-fixture"}))
    }
    async fn socket(State(refusals): State<Arc<AtomicUsize>>, ws: WebSocketUpgrade) -> axum::response::Response {
        ws.protocols(["hermes-gateway-v1"]).on_upgrade(move |mut socket| async move {
            while let Some(Ok(WsMessage::Text(text))) = socket.recv().await {
                let request: Value = serde_json::from_str(&text).unwrap();
                let params = request["params"].clone();
                let reply = match request["method"].as_str().unwrap() {
                    "session.list" => {
                        // The rules measured on the live canonical gateway: a closed key set,
                        // `limit` in 1..=200, and a non-empty `query` only beside scope=stored.
                        let declared = ["limit", "title", "include_hidden", "scope", "workspace", "picker", "query", "cursor"];
                        let unknown: Vec<&str> = params.as_object().unwrap().keys()
                            .map(String::as_str).filter(|key| !declared.contains(key)).collect();
                        let limit = params.get("limit").and_then(Value::as_i64);
                        let query = params.get("query").and_then(Value::as_str);
                        let refusal = if !unknown.is_empty() {
                            Some(json!({"reason":"invalid_params","fields":unknown}))
                        } else if limit.is_none_or(|limit| !(1..=200).contains(&limit)) {
                            Some(json!({"reason":"invalid_params"}))
                        } else if params.get("query").is_some()
                            && (params["scope"] != "stored" || query.is_none_or(|text| text.trim().is_empty())) {
                            Some(json!({"reason":"invalid_params","field":"query"}))
                        } else {
                            None
                        };
                        match refusal {
                            Some(data) => {
                                refusals.fetch_add(1, Ordering::SeqCst);
                                json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":4001,"message":"invalid_params","data":data}})
                            }
                            None => {
                                assert_eq!(params, json!({"scope":"stored","limit":10,"picker":true}), "a latched connection lists in the stock shape");
                                json!({"jsonrpc":"2.0","id":request["id"],"result":{"sessions":[{"id":"saved","title":"Saved chat"}]}})
                            }
                        }
                    }
                    "session.create" => {
                        assert_eq!(params, json!({"title":"New chat","source":"gui","request_id":"creation"}),
                            "the refused list latched the dialect before the create");
                        json!({"jsonrpc":"2.0","id":request["id"],"result":{"stored_session_id":"saved","session_id":"live"}})
                    }
                    "session.resume" => {
                        assert_eq!(params, json!({"session_id":"saved"}),
                            "the canonical backend resumes by stored id, with no session.activate");
                        json!({"jsonrpc":"2.0","id":request["id"],"result":{"stored_session_id":"saved","session_id":"saved","messages":[]}})
                    }
                    method => panic!("unexpected method {method}"),
                };
                if socket.send(WsMessage::Text(reply.to_string().into())).await.is_err() { break; }
            }
        })
    }

    let refusals = Arc::new(AtomicUsize::new(0));
    let router = Router::new()
        .route("/api/auth/ws-ticket", post(ticket))
        .route("/api/ws", get(socket))
        .with_state(refusals.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let root = tempfile::tempdir().unwrap();
    // A pasted token: the route has no sign-in record to read a dialect from, so its first
    // call is the Mercury shape and the gateway's refusal is the only evidence there is.
    let conn = Connection::new(root.path().to_owned(), Route::Remote {
        profile: None,
        origin: base, stock_base: None, token: "pasted-token".into(), binding: "pasted".into(), tls_ca: None, tls_pin: None,
    }, Config::default());
    assert!(!conn.is_stock());
    let list = conn.request("session.list", json!({"scope":"stored","query":"","archive":"active","limit":10})).await.unwrap();
    assert_eq!(list["sessions"][0]["id"], "saved");
    assert!(conn.is_stock(), "a refused Mercury shape proves the gateway is stock");
    let again = conn.request("session.list", json!({"scope":"stored","query":"","archive":"active","limit":10})).await.unwrap();
    assert_eq!(again["sessions"][0]["id"], "saved");
    assert_eq!(refusals.load(Ordering::SeqCst), 1, "a latched connection never asks twice");
    let created = conn.request("session.create", json!({"title":"New chat","source":"gui","request_id":"creation"})).await.unwrap();
    assert_eq!(created["stored_session_id"], "saved");
    assert_eq!(conn.resume("saved", true).await.unwrap()["session_id"], "saved");
    conn.close();
    server.abort();
}

#[test]
fn only_a_remote_that_has_not_switched_has_another_shape_to_try() {
    assert!(can_replay(true, false), "a remote still speaking the canonical shape");
    assert!(!can_replay(true, true), "a remote that already switched has nothing left to try");
    assert!(!can_replay(false, false), "a local route never replays a stock shape");
    assert!(!can_replay(false, true));
}

#[tokio::test]
async fn a_refusal_that_is_not_about_the_contract_is_never_replayed() {
    use axum::{
        Json, Router,
        extract::{State, WebSocketUpgrade, ws::Message as WsMessage},
        http::HeaderMap,
        routing::{get, post},
    };
    use std::sync::atomic::AtomicUsize;

    async fn ticket(headers: HeaderMap) -> Json<Value> {
        assert_eq!(headers["authorization"], "Bearer pasted-token");
        Json(json!({"ticket":"refusal-fixture"}))
    }
    async fn socket(State(calls): State<Arc<AtomicUsize>>, ws: WebSocketUpgrade) -> axum::response::Response {
        ws.protocols(["hermes-gateway-v1"]).on_upgrade(move |mut socket| async move {
            while let Some(Ok(WsMessage::Text(text))) = socket.recv().await {
                let request: Value = serde_json::from_str(&text).unwrap();
                calls.fetch_add(1, Ordering::SeqCst);
                let reply = match request["method"].as_str().unwrap() {
                    "session.list" => json!({"jsonrpc":"2.0","id":request["id"],
                        "error":{"code":4003,"message":"permission_denied","data":{"reason":"permission_denied"}}}),
                    method => panic!("unexpected method {method}"),
                };
                if socket.send(WsMessage::Text(reply.to_string().into())).await.is_err() { break; }
            }
        })
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let router = Router::new()
        .route("/api/auth/ws-ticket", post(ticket))
        .route("/api/ws", get(socket))
        .with_state(calls.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let root = tempfile::tempdir().unwrap();
    let conn = Connection::new(root.path().to_owned(), Route::Remote {
        profile: None, origin: base, stock_base: None, token: "pasted-token".into(),
        binding: "pasted".into(), tls_ca: None, tls_pin: None,
    }, Config::default());
    let reply = conn.request("session.list", json!({"scope":"stored","limit":10})).await;
    assert!(reply.is_err(), "a refusal about permissions is the answer");
    assert!(reply.unwrap_err().contains("permission_denied"), "and it names the reason");
    assert_eq!(calls.load(Ordering::SeqCst), 1, "no second shape is tried for it");
    conn.close();
    server.abort();
}

#[tokio::test]
async fn a_refused_replay_latches_nothing_and_the_fallback_keeps_the_page() {
    use axum::{
        Json, Router,
        extract::{State, WebSocketUpgrade, ws::Message as WsMessage},
        http::HeaderMap,
        routing::{get, post},
    };
    use std::sync::atomic::AtomicUsize;

    // Mode 0: every list is refused, so both shapes fail. Mode 1: the canonical shape is
    // refused and the polling shape is accepted, and it must still carry the asked page.
    async fn ticket(headers: HeaderMap) -> Json<Value> {
        assert_eq!(headers["authorization"], "Bearer pasted-token");
        Json(json!({"ticket":"replay-fixture"}))
    }
    async fn socket(State(mode): State<Arc<AtomicUsize>>, ws: WebSocketUpgrade) -> axum::response::Response {
        ws.protocols(["hermes-gateway-v1"]).on_upgrade(move |mut socket| async move {
            while let Some(Ok(WsMessage::Text(text))) = socket.recv().await {
                let request: Value = serde_json::from_str(&text).unwrap();
                let params = request["params"].clone();
                let reply = match request["method"].as_str().unwrap() {
                    "session.list" => {
                        let polling = params.get("scope").is_none();
                        let refuse = mode.load(Ordering::SeqCst) == 0 || !polling;
                        if refuse {
                            json!({"jsonrpc":"2.0","id":request["id"],
                                "error":{"code":4001,"message":"invalid_params","data":{"reason":"invalid_params"}}})
                        } else {
                            assert_eq!(params["limit"], json!(1_000),
                                "the fallback keeps the page the sidebar asked for");
                            json!({"jsonrpc":"2.0","id":request["id"],"result":{"sessions":[]}})
                        }
                    }
                    method => panic!("unexpected method {method}"),
                };
                if socket.send(WsMessage::Text(reply.to_string().into())).await.is_err() { break; }
            }
        })
    }

    for (mode_value, expect_ok, expect_latched) in [(0usize, false, false), (1usize, true, true)] {
        let mode = Arc::new(AtomicUsize::new(mode_value));
        let router = Router::new()
            .route("/api/auth/ws-ticket", post(ticket))
            .route("/api/ws", get(socket))
            .with_state(mode.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let root = tempfile::tempdir().unwrap();
        let conn = Connection::new(root.path().to_owned(), Route::Remote {
            profile: None, origin: base, stock_base: None, token: "pasted-token".into(),
            binding: "pasted".into(), tls_ca: None, tls_pin: None,
        }, Config::default());
        // A route already known to be stock: its first listing is the canonical shape, which is
        // what the older gateway refuses before the polling shape is tried.
        conn.stock.store(true, Ordering::SeqCst);
        let asked = json!({"scope":"stored","query":"","archive":"active","limit":1_000});
        let reply = conn.request("session.list", asked).await;
        assert_eq!(reply.is_ok(), expect_ok, "mode {mode_value}");
        assert_eq!(conn.legacy.load(Ordering::SeqCst), expect_latched,
            "only a replay that succeeded latches the dialect (mode {mode_value})");
        conn.close();
        server.abort();
    }
}

#[tokio::test]
async fn an_activation_the_backend_cannot_serve_falls_through_or_surfaces() {
    use axum::{
        Json, Router,
        extract::{State, WebSocketUpgrade, ws::Message as WsMessage},
        http::HeaderMap,
        routing::{get, post},
    };
    use std::sync::atomic::AtomicUsize;

    // Mode 0: the backend has no `session.activate`; mode 1: it refuses it outright.
    async fn ticket(headers: HeaderMap) -> Json<Value> {
        assert_eq!(headers["authorization"], "Bearer pasted-token");
        Json(json!({"ticket":"activate-fixture"}))
    }
    async fn socket(State(mode): State<Arc<AtomicUsize>>, ws: WebSocketUpgrade) -> axum::response::Response {
        ws.protocols(["hermes-gateway-v1"]).on_upgrade(move |mut socket| async move {
            while let Some(Ok(WsMessage::Text(text))) = socket.recv().await {
                let request: Value = serde_json::from_str(&text).unwrap();
                let reply = match request["method"].as_str().unwrap() {
                    "session.activate" => match mode.load(Ordering::SeqCst) {
                        0 => json!({"jsonrpc":"2.0","id":request["id"],
                            "error":{"code":-32601,"message":"unknown method: session.activate"}}),
                        _ => json!({"jsonrpc":"2.0","id":request["id"],
                            "error":{"code":4003,"message":"permission_denied","data":{"reason":"permission_denied"}}}),
                    },
                    "session.resume" => json!({"jsonrpc":"2.0","id":request["id"],
                        "result":{"stored_session_id":"saved","session_id":"saved","messages":[]}}),
                    method => panic!("unexpected method {method}"),
                };
                if socket.send(WsMessage::Text(reply.to_string().into())).await.is_err() { break; }
            }
        })
    }

    for (mode_value, expect_ok) in [(0usize, true), (1usize, false)] {
        let mode = Arc::new(AtomicUsize::new(mode_value));
        let router = Router::new()
            .route("/api/auth/ws-ticket", post(ticket))
            .route("/api/ws", get(socket))
            .with_state(mode.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let root = tempfile::tempdir().unwrap();
        let conn = Connection::new(root.path().to_owned(), Route::Remote {
            profile: None, origin: base, stock_base: None, token: "pasted-token".into(),
            binding: "pasted".into(), tls_ca: None, tls_pin: None,
        }, Config::default());
        // A polling connection with a live runtime: resume() takes the activation path.
        conn.stock.store(true, Ordering::SeqCst);
        conn.legacy.store(true, Ordering::SeqCst);
        conn.remember_stock_session("saved", &json!({"session_id":"live"})).unwrap();
        conn.connect().await.unwrap();
        let resumed = conn.resume("saved", true).await;
        assert_eq!(resumed.is_ok(), expect_ok, "mode {mode_value}: {resumed:?}");
        if expect_ok { assert_eq!(resumed.unwrap()["session_id"], "saved"); }
        conn.close();
        server.abort();
    }
}

#[tokio::test]
async fn a_rejected_dashboard_sign_in_refreshes_the_root_ticket_once() {
    use axum::{Json, Router, extract::WebSocketUpgrade, http::{HeaderMap, StatusCode},
        response::IntoResponse, routing::{get, post}};
    use std::sync::atomic::AtomicUsize;

    // One root socket serves every profile, so one sign-in and one ticket belong to the host,
    // not to a `/p/<name>` mount: a rejected ticket rotates that gateway's token exactly once.
    let refreshes = Arc::new(AtomicUsize::new(0));
    let count = refreshes.clone();
    let router = Router::new()
        .route("/auth/native/refresh", post(move |Json(body): Json<Value>| {
            count.fetch_add(1, Ordering::SeqCst);
            async move {
                assert_eq!(body["refresh_token"], "stock-refresh-fixture");
                Json(json!({"access_token":"renewed","expires_at":chrono::Utc::now().timestamp()+3600}))
            }
        }))
        .route("/api/auth/ws-ticket", post(|headers: HeaderMap| async move {
            match headers["authorization"].to_str().unwrap() {
                "Bearer renewed" => Json(json!({"ticket":"renewed-ticket"})).into_response(),
                _ => StatusCode::UNAUTHORIZED.into_response(),
            }
        }))
        .route("/api/ws", get(|ws: WebSocketUpgrade| async move {
            ws.protocols(["hermes-gateway-v1"]).on_upgrade(|mut socket| async move {
                while socket.recv().await.is_some() {}
            })
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let root = tempfile::tempdir().unwrap();
    super::super::gateway_oauth::save_stock_fixture_login(root.path(), &base);
    let dashboard = Route::remote(root.path(), &base, "").unwrap();
    let worker = dashboard.clone().for_stock_profile("worker").unwrap();
    assert_eq!(worker.auth_origin(), Some(base.as_str()), "a profile shares the host's sign-in");
    assert_ne!(dashboard.view_key(), worker.view_key(), "each profile is its own view");
    assert_eq!(worker.stock_profile(), Some("worker"));
    let worker = Connection::new(root.path().into(), worker, Config::default());
    worker.connect().await.unwrap();
    assert_eq!(refreshes.load(Ordering::SeqCst), 1, "one rejection rotates the token once");
    worker.close();
    server.abort();
}

#[tokio::test]
async fn two_gateway_connections_remain_independent() {
    use axum::{Router, Json, extract::{State, WebSocketUpgrade, ws::Message as WsMessage}, http::HeaderMap, routing::{get, post}};
    async fn fixture(label: &'static str) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().route("/api/auth/ws-ticket", post(|State(label): State<&'static str>, headers: HeaderMap| async move {
            assert_eq!(headers["authorization"], format!("Bearer {label}"));
            Json(json!({"ticket":label}))
        })).route("/api/ws", get(|State(label): State<&'static str>, ws: WebSocketUpgrade| async move {
            ws.protocols(["hermes-gateway-v1"]).on_upgrade(move |mut socket| async move {
                while let Some(Ok(WsMessage::Text(text))) = socket.recv().await {
                    let request: Value = serde_json::from_str(&text).unwrap();
                    let mut reply = json!({"jsonrpc":"2.0","id":request["id"]});
                    if request["method"] == "session.create" {
                        let message = if request["params"]["idempotency_key"] == "native-key" {
                            "idempotency_key is a stock-only compatibility parameter"
                        } else {
                            "unexpected retry"
                        };
                        reply["error"] = json!({"code":-32602,"message":message});
                    } else {
                        reply["result"] = json!({"gateway":label});
                    }
                    if socket.send(WsMessage::Text(reply.to_string().into())).await.is_err() { break; }
                }
            })
        })).with_state(label);
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
        base
    }
    let first = fixture("first").await;
    let second = fixture("second").await;
    let root = tempfile::tempdir().unwrap();
    let a = Connection::new(root.path().to_owned(), Route::Remote { profile: None, origin:first, stock_base: None, token:"first".into(), binding:"a".into(), tls_ca: None, tls_pin: None }, Config::default());
    let b = Connection::new(root.path().to_owned(), Route::Remote { profile: None, origin:second, stock_base: None, token:"second".into(), binding:"b".into(), tls_ca: None, tls_pin: None }, Config::default());
    let (a_result, b_result) = tokio::join!(a.request("session.list", json!({})), b.request("session.list", json!({})));
    assert_eq!(a_result.unwrap()["gateway"], "first");
    assert_eq!(b_result.unwrap()["gateway"], "second");
    assert!(a.is_open() && b.is_open());
    assert_eq!(a.request("session.list", json!({})).await.unwrap()["gateway"], "first");
    let error = a.request("session.create", json!({"idempotency_key":"native-key"})).await.unwrap_err();
    assert!(error.contains("stock-only compatibility parameter"), "{error}");
    a.close(); b.close();
}

#[tokio::test]
async fn remote_settings_retry_fences_and_return_other_errors_without_retrying() {
    use axum::{Json, Router, extract::{State, WebSocketUpgrade, ws::Message as WsMessage}, routing::{get, post}};
    type Requests = Arc<std::sync::Mutex<Vec<Value>>>;
    let requests: Requests = Arc::default();
    let router = Router::new()
        .route("/api/auth/ws-ticket", post(|| async { Json(json!({"ticket":"settings-fixture"})) }))
        .route("/api/ws", get(|State(requests): State<Requests>, ws: WebSocketUpgrade| async move {
            ws.protocols(["hermes-gateway-v1"]).on_upgrade(move |mut socket| async move {
                while let Some(Ok(WsMessage::Text(text))) = socket.recv().await {
                    let request: Value = serde_json::from_str(&text).unwrap();
                    let method = request["method"].as_str().unwrap();
                    let sid = &request["params"]["session_id"];
                    let attempt = {
                        let mut seen = requests.lock().unwrap();
                        seen.push(request.clone());
                        seen.iter().filter(|call| call["method"] == method && call["params"]["session_id"] == *sid).count()
                    };
                    let mut reply = json!({"jsonrpc":"2.0", "id":request["id"]});
                    let conflict = match (method, sid.as_str(), attempt) {
                        ("session.resume", _, attempt) => {
                            reply["result"] = json!({"revision":attempt,"execution_generation":attempt+10,
                                "info":{"model":"gateway-model","generation_options":{"temperature":attempt as f64/10.0,"provider_group":"xai"}}});
                            None
                        }
                        ("session.mutate", Some("chat"), 1) => Some("revision_conflict"),
                        ("session.mutate", Some("chat"), 2) => Some("stale_generation"),
                        ("session.mutate", Some("busy"), _) => Some("session_busy"),
                        _ => {
                            reply["result"] = json!({});
                            None
                        }
                    };
                    if let Some(reason) = conflict {
                        reply["error"] = json!({"code":-32000, "message":reason, "data":{"reason":reason}});
                    }
                    if socket.send(WsMessage::Text(reply.to_string().into())).await.is_err() { break; }
                }
            })
        })).with_state(requests.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let root = tempfile::tempdir().unwrap();
    let connection = Connection::new(root.path().into(), Route::Remote {
        profile: None,
        origin, stock_base: None, token: "fixture".into(), binding: "test".into(), tls_ca: None, tls_pin: None,
    }, Config::default());
    connection.connect().await.unwrap();

    let edits = json!({"max_output_tokens":72}).as_object().unwrap().clone();
    let current = connection.configure_remote_options("chat", &edits).await.unwrap();
    let error = connection.configure_remote_options("busy", &edits).await.unwrap_err();
    assert!(error.contains("session_busy"), "{error}");
    let seen = requests.lock().unwrap();
    let edits: Vec<_> = seen.iter().filter(|call| call["method"] == "session.mutate").map(|call| &call["params"]).collect();
    assert_eq!(edits.len(), 4);
    for (revision, edit) in (1..=3).zip(&edits) {
        assert_eq!(edit["expected_revision"], revision);
        assert_eq!(edit["expected_generation"], revision + 10);
        assert_eq!(edit["payload"]["model"], "gateway-model");
        assert_eq!(edit["payload"]["generation_options"], json!({"max_output_tokens":72, "temperature":f64::from(revision)/10.0, "provider_group":"xai"}));
    }
    assert_eq!(edits[3]["session_id"], "busy");
    assert_eq!(current["info"]["generation_options"], edits[2]["payload"]["generation_options"]);
    drop(seen);
    connection.close();
    server.abort();
}

#[test]
fn remote_cache_isolated_by_gateway_and_sign_in() {
    let root = tempfile::tempdir().unwrap();
    let route = |origin: &str, binding: &str| Route::Remote { profile: None, origin: origin.into(), stock_base: None, token: String::new(), binding: binding.into(), tls_ca: None, tls_pin: None };
    let a = route("https://a.example", "member-one");
    let b = route("https://b.example", "member-one");
    let c = route("https://a.example", "member-two");
    let path = |route: &Route| remote_summary(root.path(), &route.view_key().unwrap(), &json!({"id":"same"})).unwrap().directory;
    assert_ne!(path(&a), path(&b));
    assert_ne!(path(&a), path(&c));
}
#[test]
fn scope_selection_uses_the_gateway_project_id() {
    let root = tempfile::tempdir().unwrap();
    let rows = [json!({"id":"general","project_id":null}), json!({"id":"project","project_id":"p1"}), json!({"id":"other","project_id":"p2"})];
    let sessions: Vec<_> = rows.iter().map(|row| remote_summary(root.path(), "binding", row).unwrap()).collect();
    assert_eq!(scoped_sessions(sessions.clone(), None)[0].id, "general");
    let selected = scoped_sessions(sessions, Some("p1"));
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].id, "project");
}
#[test]
fn typed_audiences_never_put_roster_or_retired_chats_in_general() {
    let general=json!({"project_id":null,"audience":{"kind":"general"},"roster_audience":null});
    let project=json!({"project_id":"p1","audience":{"kind":"project","project_id":"p1"},"roster_audience":null});
    let bot=json!({"project_id":null,"audience":{"kind":"bot","registration_id":"b1","profile_name":"ada"}});
    let group=json!({"project_id":null,"audience":{"kind":"group","group_id":"g1"}});
    let retired=json!({"project_id":null,"audience":{"kind":"retired"}});
    assert!(in_project_scope(&general,None)); assert!(in_project_scope(&project,Some("p1")));
    for row in [&bot,&group,&retired,&json!({"project_id":null})] {assert!(!in_project_scope(row,None));}
    let expected=mercury_library::RosterAudience::Bot{registration_id:"b1".into(),profile_name:"ada".into()};
    assert!(snapshot_in_scope(&bot,None,Some(&expected),true));
    assert!(!snapshot_in_scope(&group,None,Some(&expected),true));
    assert!(!snapshot_in_scope(&json!({}),None,Some(&expected),false));
}

#[tokio::test]
#[ignore = "requires MERCURY_TEST_GATEWAY_EXE pointing at the bundled gateway worker"]
async fn real_gateway_roster_opens_typed_bot_and_group_chats() {
    struct Worker(std::process::Child);
    impl Drop for Worker { fn drop(&mut self) {let _=self.0.kill();let _=self.0.wait();} }
    let home=tempfile::tempdir().unwrap();
    let library=mercury_library::Library::open(home.path()).unwrap();
    let a=library.create_bot("Ada", "", "", "").unwrap();
    let b=library.create_bot("Bo", "", "", "").unwrap();
    let a_id=library.bot_registration(&a.name).unwrap();
    let b_id=library.bot_registration(&b.name).unwrap();
    let workspace=home.path().join("project"); std::fs::create_dir(&workspace).unwrap();
    let project=library.add_project(&workspace).unwrap();
    let provider = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), ..Default::default() };
    let executable=std::env::var_os("MERCURY_TEST_GATEWAY_EXE").expect("set MERCURY_TEST_GATEWAY_EXE");
    let mut command=std::process::Command::new(executable);
    command.args(["gateway","run","--ephemeral-token","--port","0","--data-dir"]).arg(home.path())
        .env("HERMES_HOME",home.path().join("stock-home")).env("MERCURY_BASE_URL","http://127.0.0.1:1/v1").env("MERCURY_MODEL","fixture")
        .env_remove("MERCURY_API_KEY").env_remove("OPENAI_API_KEY").env_remove("OPENROUTER_API_KEY").env_remove("ANTHROPIC_API_KEY")
        .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    #[cfg(windows)] {use std::os::windows::process::CommandExt;command.creation_flags(0x08000000);}
    let _worker=Worker(command.spawn().unwrap());
    let deadline=tokio::time::Instant::now()+Duration::from_secs(15);
    loop {if mercury_gateway::owner::discover(home.path()).await.unwrap().is_some(){break;} assert!(tokio::time::Instant::now()<deadline,"gateway did not start");tokio::time::sleep(Duration::from_millis(50)).await;}
    let conn=Connection::new(home.path().to_owned(),Route::Local,provider);
    let bots=conn.request("bots.list",json!({})).await.unwrap();
    assert!(bots["bots"].as_array().unwrap().iter().any(|row|row["id"]==a_id));
    let opened=conn.request("bots.open",json!({"bot_id":a_id})).await.unwrap();
    let bot_session=opened["session_id"].as_str().unwrap();
    let bot=conn.request("session.resume",json!({"session_id":bot_session})).await.unwrap();
    let expected=mercury_library::RosterAudience::Bot{registration_id:a_id.clone(),profile_name:a.name};
    assert!(snapshot_in_scope(&bot,None,Some(&expected),true));
    let group=conn.request("groups.create",json!({"name":"Research","members":[a_id,b_id]})).await.unwrap();
    let group_id=group["group"]["id"].as_str().unwrap().to_owned();
    let updated=conn.request("groups.update",json!({"group_id":group_id,"name":"Research team","members":[a_id,b_id]})).await.unwrap();
    assert_eq!(updated["group"]["name"],"Research team");
    let groups=conn.request("groups.list",json!({})).await.unwrap();
    assert!(groups["groups"].as_array().unwrap().iter().any(|row|row["id"]==group_id));
    let opened=conn.request("groups.open",json!({"group_id":group_id})).await.unwrap();
    let group_session=opened["session_id"].as_str().unwrap();
    let snapshot=conn.request("session.resume",json!({"session_id":group_session})).await.unwrap();
    let audience=mercury_library::RosterAudience::Group{group_id:group_id.clone()};
    assert!(snapshot_in_scope(&snapshot,None,Some(&audience),true));
    let general=conn.request("session.create",json!({"source":"gui","title":"General"})).await.unwrap();
    let project_chat=conn.request("session.create",json!({"source":"gui","title":"Project","project_id":project.id})).await.unwrap();
    let list=conn.request("session.list",json!({"scope":"stored"})).await.unwrap();
    assert_eq!(list["audience_available"],true);
    let rows=list["sessions"].as_array().unwrap();
    let general_row=rows.iter().find(|row|row["id"]==general["session_id"]).unwrap();
    let project_row=rows.iter().find(|row|row["id"]==project_chat["session_id"]).unwrap();
    assert!(in_project_scope(general_row,None)); assert!(!in_project_scope(project_row,None));
    assert!(in_project_scope(project_row,Some(&project.id)));
    for row in list["sessions"].as_array().unwrap() { if row["id"]==bot_session || row["id"]==group_session {assert!(!in_project_scope(row,None));} }
    conn.request("groups.delete",json!({"group_id":group_id})).await.unwrap();
    let archived=conn.request("session.list",json!({"scope":"stored","archive":"all"})).await.unwrap();
    let retired=archived["sessions"].as_array().unwrap().iter().find(|row|row["id"]==group_session).expect("deleted group chat is retained");
    assert_eq!(retired["audience"]["kind"],"retired"); assert!(!in_project_scope(retired,None));
    conn.close();
}
#[test]
fn failed_and_interrupted_completions_keep_their_outcomes() {
    assert_eq!(
        terminal_status(&json!({"status":"error","error":"provider offline"})),
        Some(Status::Failed("provider offline".into()))
    );
    assert_eq!(
        terminal_status(&json!({"status":"interrupted"})),
        Some(Status::Interrupted)
    );
}
#[test]
fn stock_snapshot_preserves_tool_identity() {
    let h = history(&json!({"messages":[{"role":"user","content":"clock"},{"role":"assistant","tool_calls":[{"id":"x","function":{"name":"time","arguments":"{}"}}]},{"role":"tool","tool_call_id":"x","content":"ok"}]})).unwrap();
    assert!(
        matches!(&h.turns[0].entries[0], Entry::Assistant {calls,..} if calls[0].id == "x")
    );
    assert!(matches!(&h.turns[0].entries[1], Entry::Tool{id,..} if id == "x"));
}

#[tokio::test]
async fn a_terminal_page_never_needs_a_socket_or_returns_an_invalid_continuation() {
    let root = tempfile::tempdir().unwrap();
    let conn = Connection::new(root.path().to_owned(), Route::Local, Config::default());
    for (rows, cursor, expected) in [
        (json!([]), json!("empty"), json!([])),
        (json!([{"id":"a"}]), json!("  "), json!([{"id":"a"}])),
        (json!([{"id":"a"}]), json!(3), json!([{"id":"a"}])),
        (json!([{"id":"a"}]), json!("same"), json!([{"id":"a"}])),
        (json!([{"session_id":"a","title":"old"},{"id":"a","title":"new"}]), Value::Null,
            json!([{"session_id":"a","title":"old"}])),
    ] {
        let page = json!({"sessions":rows,"next_cursor":cursor,"scope":"stored"});
        let listing = conn.rest_of_stock_listing(page, &json!({"cursor":"same"}), 5).await.unwrap();
        assert_eq!(listing, json!({"sessions":expected,"next_cursor":null,"scope":"stored"}));
    }
    let page = json!({"sessions":[{"id":"one"},{"id":"two"}],"next_cursor":"next"});
    let listing = conn.rest_of_stock_listing(page, &json!({}), 1).await.unwrap();
    assert_eq!(listing["sessions"], json!([{"id":"one"}]));
}

fn mixed_or_cycling_page(request: &Value, limit: u64) -> Value {
    let params = &request["params"];
    if params["query"] == "mixed" {
        let (rows, next) = match params["cursor"].as_str() {
            None => (json!([{"session_id":"A"}, {"title":"unusable"}, {"id":"x".repeat(257)}]), json!("more")),
            Some("more") => {
                assert_eq!(limit, 2);
                (json!([{"id":"A"}, {"session_id":"B","id":"old"}]), json!("last"))
            }
            Some("last") => {
                assert_eq!(limit, 1);
                (json!([{"id":"C"}]), Value::Null)
            }
            _ => panic!("unexpected continuation"),
        };
        json!({"jsonrpc":"2.0","id":request["id"],"result":{"sessions":rows,"next_cursor":next}})
    } else {
        assert_eq!(params["picker"], true);
        assert_eq!(params["include_hidden"], true);
        let (rows, cursor) = match params["cursor"].as_str() {
            None => (json!([{"id":"first"},{"id":"second"}]), "page-a"),
            Some("page-a") => (json!([{"id":"second"},{"id":"third"}]), "page-b"),
            Some("page-b") => (json!([{"id":"fourth"}]), "page-a"),
            other => panic!("unexpected cursor {other:?}"),
        };
        json!({"jsonrpc":"2.0","id":request["id"],"result":{"sessions":rows,"next_cursor":cursor}})
    }
}

#[tokio::test]
async fn a_hosted_agent_lists_past_the_gateways_page_cap() {
    use axum::{Json, Router, extract::{WebSocketUpgrade, ws::Message as WsMessage}, routing::{get, post}};
    // The canonical gateway: stored scope, at most 200 rows a call, a cursor for the rest.
    let router = Router::new()
        .route("/api/auth/ws-ticket", post(|| async { Json(json!({"ticket":"fixture"})) }))
        .route("/api/ws", get(|ws: WebSocketUpgrade| async move {
            ws.protocols(["hermes-gateway-v1"]).on_upgrade(|mut socket| async move {
                while let Some(Ok(WsMessage::Text(text))) = socket.recv().await {
                    let request: Value = serde_json::from_str(&text).unwrap();
                    let params = &request["params"];
                    let limit = params["limit"].as_u64().unwrap_or(200);
                    let reply = if request["method"] == "session.search" {
                        json!({"jsonrpc":"2.0","id":request["id"],"result":{
                            "sessions":[{"id":"hit"}],"next_cursor":"10"}})
                    } else if request["method"] != "session.list" || params["scope"] != "stored" || !(1..=200).contains(&limit) {
                        json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":4001,"message":"invalid_params"}})
                    } else if matches!(params["query"].as_str(), Some("mixed" | "cycle")) {
                        mixed_or_cycling_page(&request, limit)
                    } else if matches!(params["query"].as_str(), Some("shift" | "overlap" | "moving" | "empty")) {
                        let page = params["cursor"].as_str().unwrap_or("0").parse::<usize>().unwrap();
                        assert!(page < 6, "unbounded overlap");
                        let (rows, next) = match (params["query"].as_str().unwrap(), page) {
                            ("shift", 2) => (json!([{"id":"B"}]), Value::Null),
                            ("empty", 1) => (json!([]), json!("2")),
                            ("moving", 2 | 3) => (json!([{"id":"B"}]), json!((page + 1).to_string())),
                            ("moving", 4) => (json!([{"id":"C"}]), Value::Null),
                            _ => (json!([{"id":"A"}]), json!((page + 1).to_string())),
                        };
                        json!({"jsonrpc":"2.0","id":request["id"],"result":{"sessions":rows,"next_cursor":next}})
                    } else if params["query"] == "duplicate" {
                        let cursor = if params["cursor"].is_null() { "next" } else { "different" };
                        json!({"jsonrpc":"2.0","id":request["id"],"result":{"sessions":[{"id":"same"}],"next_cursor":cursor}})
                    } else {
                        if params["cursor"] == "stuck" || limit == 3 {
                            // A gateway whose cursor never advances: one row, then empty pages.
                            let rows = if params["cursor"] == "stuck" { json!([]) } else { json!([{"id":"only"}]) };
                            let reply = json!({"jsonrpc":"2.0","id":request["id"],"result":{"sessions":rows,"next_cursor":"stuck"}});
                            if socket.send(WsMessage::Text(reply.to_string().into())).await.is_err() { break; }
                            continue;
                        }
                        let start: u64 = params["cursor"].as_str().map_or(0, |cursor| cursor.parse().unwrap());
                        let end = (start + limit).min(250);
                        let rows: Vec<_> = (start..end).map(|n| json!({"id":format!("chat-{n}")})).collect();
                        json!({"jsonrpc":"2.0","id":request["id"],"result":{"sessions":rows,"scope":"stored",
                            "next_cursor": if end < 250 { json!(end.to_string()) } else { Value::Null }}})
                    };
                    if socket.send(WsMessage::Text(reply.to_string().into())).await.is_err() { break; }
                }
            })
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let root = tempfile::tempdir().unwrap();
    super::super::gateway_oauth::save_stock_fixture_login(root.path(), &base);
    let agent = Connection::new(root.path().to_owned(), Route::remote(root.path(), &base, "").unwrap(), Config::default());

    let ids = |listing: &Value| listing["sessions"].as_array().unwrap().iter()
        .map(|row| row["id"].as_str().unwrap().to_owned()).collect::<Vec<_>>();
    let all = ids(&agent.request("session.list", json!({"scope":"stored","query":"","archive":"active","limit":1000})).await.unwrap());
    assert_eq!(all.len(), 250, "the sidebar's 1,000-row window reaches past the first page");
    // Similar response fields do not authorize a follow-up session.list call.
    let search = agent.request("session.search", json!({"query":"notes","limit":2})).await.unwrap();
    assert_eq!(ids(&search), ["hit"]);
    assert_eq!(search["next_cursor"], "10");
    assert_eq!((all[0].as_str(), all[249].as_str()), ("chat-0", "chat-249"));
    let cycle = agent.request("session.list", json!({"scope":"stored","query":"cycle","include_hidden":true,"limit":12})).await.unwrap();
    assert_eq!(ids(&cycle), ["first","second","third","fourth"]);
    assert!(cycle["next_cursor"].is_null(), "a cycle never becomes a continuation");
    let mixed = agent.request("session.list", json!({"query":"mixed","limit":3})).await.unwrap();
    let summaries = mixed["sessions"].as_array().unwrap().iter()
        .map(|row| remote_summary(root.path(), "fixture", row).unwrap().id).collect::<Vec<_>>();
    assert_eq!(summaries, ["A", "B", "C"]);
    assert!(mixed["next_cursor"].is_null());
    let repeated = agent.request("session.list", json!({"query":"duplicate","limit":8})).await.unwrap();
    assert_eq!(ids(&repeated), ["same"]);
    assert!(repeated["next_cursor"].is_null());
    let shifted = agent.request("session.list", json!({"query":"shift","limit":2})).await.unwrap();
    assert_eq!(ids(&shifted), ["A", "B"]);
    assert!(shifted["next_cursor"].is_null());
    let bounded = agent.request("session.list", json!({"query":"overlap","limit":8})).await.unwrap();
    assert_eq!(ids(&bounded), ["A"]);
    assert_eq!(bounded["next_cursor"], "3");
    let moving = agent.request("session.list", json!({"query":"moving","limit":3})).await.unwrap();
    assert_eq!(ids(&moving), ["A", "B", "C"]);
    let empty = agent.request("session.list", json!({"query":"empty","limit":2})).await.unwrap();
    assert_eq!(ids(&empty), ["A"]);
    assert!(empty["next_cursor"].is_null());
    let partial = agent.request("session.list", json!({"scope":"stored","limit":220})).await.unwrap();
    let some = ids(&partial);
    assert_eq!(some.len(), 220, "the next page asks only for what is still missing");
    assert_eq!(partial["next_cursor"], "220");
    let last = agent.request("session.list", json!({"scope":"stored","cursor":partial["next_cursor"],"limit":50})).await.unwrap();
    assert_eq!(ids(&last), all[220..]);
    assert!(last["next_cursor"].is_null());
    let one = ids(&agent.request("session.list", json!({"scope":"stored","limit":1})).await.unwrap());
    assert_eq!(one, ["chat-0"], "a page that meets the limit stops there");
    let stuck = ids(&agent.request("session.list", json!({"scope":"stored","limit":3})).await.unwrap());
    assert_eq!(stuck, ["only"], "an empty page ends the listing even with a cursor");
    agent.close();
    server.abort();
}

#[tokio::test]
async fn only_a_canonical_stock_listing_follows_a_cursor() {
    use axum::{Json, Router, extract::{WebSocketUpgrade, ws::Message as WsMessage}, routing::{get, post}};
    // A Mercury gateway that happens to send a cursor: it is not the canonical paging contract.
    let router = Router::new()
        .route("/api/auth/ws-ticket", post(|| async { Json(json!({"ticket":"fixture"})) }))
        .route("/api/ws", get(|ws: WebSocketUpgrade| async move {
            ws.protocols(["hermes-gateway-v1"]).on_upgrade(|mut socket| async move {
                while let Some(Ok(WsMessage::Text(text))) = socket.recv().await {
                    let request: Value = serde_json::from_str(&text).unwrap();
                    assert!(request["params"].get("cursor").is_none(), "a Mercury gateway is never paged: {request}");
                    let reply = json!({"jsonrpc":"2.0","id":request["id"],"result":{
                        "sessions":[{"id":"first"}],"next_cursor":"more"}});
                    if socket.send(WsMessage::Text(reply.to_string().into())).await.is_err() { break; }
                }
            })
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let root = tempfile::tempdir().unwrap();
    let conn = Connection::new(root.path().to_owned(), Route::Remote {
        profile: None,
        origin: base, stock_base: None, token: "pasted-token".into(), binding: "pasted".into(), tls_ca: None, tls_pin: None,
    }, Config::default());
    let listed = conn.request("session.list", json!({"scope":"stored","limit":1000})).await.unwrap();
    assert!(!conn.is_stock());
    assert_eq!(listed["sessions"].as_array().unwrap().len(), 1);
    conn.close();
    server.abort();
}

#[tokio::test]
async fn attaching_a_stock_session_reaches_the_gateway_instead_of_answering_nothing() {
    let root = tempfile::tempdir().unwrap();
    let stock = Connection::new(root.path().to_owned(), Route::Remote {
        profile: None, origin: "http://127.0.0.1:1".into(), stock_base: Some("http://127.0.0.1:1".into()),
        token: "fixture".into(), binding: "fixture".into(), tls_ca: None, tls_pin: None,
    }, Config::default());
    assert!(stock.is_stock());
    let refused = stock.attach_session("saved").await;
    assert!(refused.is_err(), "a stock attach asks the gateway, so an unreachable one fails: {refused:?}");

    let local = Connection::new(root.path().to_owned(), Route::Local, Config::default());
    assert!(local.attach_session("saved").await.is_ok(), "a local chat needs no attach");
}

#[tokio::test]
async fn prepared_snapshots_keep_authority_and_drop_wire_history() {
    let wire = json!({
        "messages": [{"role":"user", "text":"one"}],
        "inflight":{"user":"two", "assistant":"partial"},
        "running":true, "last_sequence":32, "prompts":[{"prompt_id":"ask"}]
    });
    let expected = history(&wire).unwrap();
    let Update::Snapshot { fields, history: Ok(stock) } = prepare_snapshot(wire).await else { panic!("missing stock history") };
    assert_eq!(*stock, expected);
    assert_eq!(fields["last_sequence"], 32);
    assert_eq!(fields["prompts"][0]["prompt_id"], "ask");
    assert!(fields.get("messages").is_none() && fields.get("inflight").is_none());
    assert!(fields.get("native_history").is_none());
    let Update::Snapshot { fields, history: Ok(native) } = prepare_snapshot(json!({
        "native_history": expected, "messages": [{"role":"user","text":"different"}]
    })).await else { panic!("missing native history") };
    assert_eq!(*native, expected);
    assert_eq!(fields.get("native_history"), Some(&Value::Null));
    assert!(fields.get("messages").is_none());
    assert!(matches!(prepare_snapshot(json!({"native_history":false,"messages":[]})).await,
        Update::Snapshot { history: Err(_), .. }));
}

#[test]
fn cache_removal_treats_absence_as_done_and_reports_other_failures() {
    let home = tempfile::tempdir().unwrap();
    let missing = home.path().join("missing");
    assert_eq!(remove_cache(&missing), Ok(()), "a missing cache is already gone");
    let file = home.path().join("cache-file");
    std::fs::write(&file, b"not a directory").unwrap();
    assert!(remove_cache(&file).is_err(), "a non-directory at the cache path is a failed purge");
    assert!(file.exists(), "the failed path is left for the caller to report");
    let cache = home.path().join("cache-dir");
    std::fs::create_dir_all(cache.join("nested")).unwrap();
    assert_eq!(remove_cache(&cache), Ok(()));
    assert!(!cache.exists());
}
