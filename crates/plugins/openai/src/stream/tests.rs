use super::*;

const BOTH: [Protocol; 2] = [Protocol::Chat, Protocol::Responses];

async fn frames(protocol: Protocol, states: impl IntoIterator<Item = Value>) -> Vec<Value> {
    frames_with_usage(protocol, states, false).await
}

async fn frames_with_usage(
    protocol: Protocol,
    states: impl IntoIterator<Item = Value>,
    usage: bool,
) -> Vec<Value> {
    let mut stream = Observer::new(protocol, "test".into());
    stream.usage = usage;
    for mut state in states {
        if state["segment_ends"].is_null() {
            state["segment_ends"] = json!([]);
        }
        state["settled"] = json!(matches!(
            state["status"].as_str(),
            Some("completed" | "cancelled" | "failed")
        ));
        assert!(!stream.done);
        let receipt = json!({"run_id":"test"});
        stream.update(receipt, state);
    }
    assert!(stream.done);
    let events = futures_util::stream::iter(stream.queue.into_iter().map(Ok::<_, Infallible>));
    let body = Sse::new(events).into_response().into_body();
    let bytes = axum::body::to_bytes(body, 64 * 1024).await.unwrap();
    std::str::from_utf8(&bytes)
        .unwrap()
        .lines()
        .filter_map(|s| s.strip_prefix("data: "))
        .map(|s| {
            if s == "[DONE]" {
                json!(s)
            } else {
                serde_json::from_str(s).unwrap()
            }
        })
        .collect()
}

#[tokio::test]
async fn chat_usage_is_null_until_the_optional_empty_choices_chunk() {
    let usage = json!({"prompt_tokens":2,"completion_tokens":1,"total_tokens":3});
    let states = [
        json!({"delta":"Hi"}),
        json!({"status":"completed","text":"Hi","usage":usage}),
    ];
    let plain = frames(Protocol::Chat, states.clone()).await;
    assert!(plain.iter().all(|frame| frame.get("usage").is_none()));
    let output = frames_with_usage(Protocol::Chat, states, true).await;
    let [role, text, stop, totals, done] = output.as_slice() else {
        panic!("unexpected event sequence: {output:?}");
    };
    for chunk in [role, text, stop] {
        assert_eq!(chunk.get("usage"), Some(&Value::Null));
    }
    assert_eq!(stop["choices"][0]["finish_reason"], "stop");
    assert_eq!(totals["choices"], json!([]));
    assert_eq!(totals["usage"], usage);
    assert_eq!(done, "[DONE]");
}

fn chunks(frames: &[Value]) -> Vec<&str> {
    frames
        .iter()
        .filter_map(|frame| {
            frame["choices"][0]["delta"]["content"]
                .as_str()
                .or_else(|| frame["delta"].as_str())
        })
        .filter(|s| !s.is_empty())
        .collect()
}

fn completed(frames: &[Value]) -> bool {
    frames
        .iter()
        .any(|v| v == "[DONE]" || v["type"] == "response.completed")
}

#[tokio::test]
async fn fresh_replays_equal_text_and_utf8_suffixes_are_emitted_once() {
    for protocol in BOTH {
        let final_state = json!({"status":"completed","text":"🌍世界"});
        let replay = frames(protocol, [final_state.clone()]).await;
        assert_eq!(chunks(&replay), ["🌍世界"]);
        assert!(completed(&replay));
        for (prefix, want) in [("🌍世界", vec!["🌍世界"]), ("🌍", vec!["🌍", "世界"])]
        {
            let output = frames(protocol, [json!({"delta":prefix}), final_state.clone()]).await;
            assert_eq!(chunks(&output), want);
            assert!(completed(&output));
        }
    }
}

#[tokio::test]
async fn rewrites_and_truncations_end_with_an_explicit_error_without_appending_text() {
    for protocol in BOTH {
        for final_text in ["A revised reply", "A ", "A\nreply", ""] {
            let output = frames(
                protocol,
                [
                    json!({"delta":"A reply"}),
                    json!({"status":"completed","text":final_text}),
                ],
            )
            .await;
            assert_eq!(chunks(&output), ["A reply"]);
            assert!(!completed(&output));
            let last = output.last().unwrap();
            assert!(last["type"] == "error" || last["error"]["type"] == "server_error");
        }
    }
}

#[tokio::test]
async fn replay_gaps_ignore_partial_events_until_the_committed_suffix() {
    for protocol in BOTH {
        let output = frames(
            protocol,
            [
                json!({"delta":"first"}),
                json!({"gap":true,"delta":"incomplete"}),
                json!({"delta":"unsafe","segment_ends":[0]}),
                json!({"status":"completed","text":"first second"}),
            ],
        )
        .await;
        assert_eq!(chunks(&output), ["first", " second"]);
        assert!(completed(&output));
    }
}

#[tokio::test]
async fn chat_finishes_partial_tool_updates_from_the_receipt() {
    for answer in ["ready", "🔎 final answer"] {
        let output = frames(
            Protocol::Chat,
            [
                json!({"delta":"first🔎","segment_ends":[0,5,5]}),
                json!({"gap":true,"delta":"ignore"}),
                json!({"status":"completed","narration":["first","🔎 checking"],"text":answer}),
            ],
        )
        .await;
        assert_eq!(chunks(&output), ["first🔎", " checking", answer]);
        assert!(completed(&output));
    }

    let settled = frames(
        Protocol::Chat,
        [
            json!({"delta":"Checking"}),
            json!({"status":"completed","segment_ends":[0],"narration":["Checking now"],"text":"Ready"}),
        ],
    )
    .await;
    assert_eq!(chunks(&settled), ["Checking", " now", "Ready"]);
    assert!(completed(&settled));

    let final_gap = frames(
        Protocol::Chat,
        [
            json!({"delta":"first"}),
            json!({"delta":"second🔎","segment_ends":[0,6]}),
            json!({"gap":true,"status":"completed","narration":["first","second"],"text":"🔎 ready"}),
        ],
    )
    .await;
    assert_eq!(chunks(&final_gap), ["first", "second🔎", " ready"]);
    assert!(completed(&final_gap));
}

#[tokio::test]
async fn chat_keeps_the_final_prefix_when_an_update_was_held() {
    // A held, whitespace-only update can appear in history without streaming.
    let held = frames(
        Protocol::Chat,
        [
            json!({"delta":"Ready"}),
            json!({"status":"completed","narration":[" "],"text":"Ready"}),
        ],
    )
    .await;
    assert_eq!(chunks(&held), ["Ready"]);
    assert!(completed(&held));

    // Legacy Chat omits held narration even when later events evict the boundary.
    let legacy = frames(
        Protocol::Chat,
        [
            json!({"delta":"Ready"}),
            json!({"gap":true,"status":"completed","text":"Ready"}),
        ],
    )
    .await;
    assert_eq!(chunks(&legacy), ["Ready"]);
    assert!(completed(&legacy));

    let steered = frames(
        Protocol::Chat,
        [
            json!({"delta":"Checking"}),
            json!({"segment_ends":[0],"status":"completed","text":"Ready"}),
        ],
    )
    .await;
    assert_eq!(chunks(&steered), ["Checking", "Ready"]);
    assert!(completed(&steered));
}

#[tokio::test]
async fn chat_rejects_a_rewritten_tool_update_even_if_the_answer_has_the_same_prefix() {
    let changed = frames(
        Protocol::Chat,
        [
            json!({"delta":"check"}),
            json!({"gap":true,"status":"completed","narration":["different"],"text":"check done"}),
        ],
    )
    .await;
    assert_eq!(chunks(&changed), ["check"]);
    assert_eq!(changed.last().unwrap()["error"]["type"], "server_error");
}

#[tokio::test]
async fn tool_narration_is_separate_from_the_final_assistant_segment() {
    for protocol in BOTH {
        let output = frames(
            protocol,
            [
                json!({"delta":"One "}),
                json!({"delta":"🔎Answer","segment_ends":["🔎".len()]}),
                json!({"status":"completed","narration":["One 🔎"],"text":"Answer."}),
            ],
        )
        .await;
        if protocol == Protocol::Responses {
            assert_eq!(chunks(&output), ["One ", "🔎", "Answer", "."]);
            assert_message_items(&output, &["One 🔎", "Answer."]);
        } else {
            assert_eq!(chunks(&output), ["One ", "🔎Answer", "."]);
        }
        assert!(completed(&output));
        let settled = frames(
            protocol,
            [
                json!({"delta":"checking..."}),
                json!({"status":"completed","narration":["checking..."],"segment_ends":[0],"text":"ready"}),
            ],
        )
        .await;
        assert_eq!(chunks(&settled), ["checking...", "ready"]);
        if protocol == Protocol::Responses {
            assert_message_items(&settled, &["checking...", "ready"]);
        }
        assert!(completed(&settled));
    }
}

fn assert_message_items(events: &[Value], expected: &[&str]) {
    let output = events.last().unwrap()["response"]["output"]
        .as_array()
        .unwrap();
    let mut ids = std::collections::HashSet::new();
    for (sequence, event) in events.iter().enumerate() {
        assert_eq!(event["sequence_number"], sequence);
    }
    for (index, &text) in expected.iter().enumerate() {
        let item = &output[index];
        let id = item["id"].as_str().unwrap();
        assert!(ids.insert(id));
        assert_eq!(item["type"], "message");
        assert_eq!(item["content"][0]["text"], text);
        let frames: Vec<_> = events
            .iter()
            .filter(|e| e["output_index"] == index)
            .collect();
        assert_eq!(frames[0]["type"], "response.output_item.added");
        assert_eq!(frames[0]["item"]["id"], id);
        assert_eq!(frames[1]["type"], "response.content_part.added");
        let n = frames.len();
        assert_eq!(frames[n - 3]["type"], "response.output_text.done");
        assert_eq!(frames[n - 3]["text"], text);
        assert_eq!(frames[n - 2]["type"], "response.content_part.done");
        assert_eq!(frames[n - 2]["part"], item["content"][0]);
        assert_eq!(frames[n - 1]["type"], "response.output_item.done");
        assert_eq!(&frames[n - 1]["item"], item);
        assert!(frames[1..n - 1].iter().all(|event| event["item_id"] == id));
        let deltas: String = frames
            .iter()
            .filter_map(|event| event["delta"].as_str())
            .collect();
        assert_eq!(deltas, text);
    }
}

#[tokio::test]
async fn several_merged_narrations_use_distinct_items_and_shift_tool_indices() {
    let events = frames(Protocol::Responses, [
        json!({"delta":"first "}),
        json!({"delta":"🌍中ok","segment_ends":[4,7,7]}),
        json!({"status":"completed","narration":["first 🌍","中"],"text":"okay","tools":[{"name":"terminal","approved":true}]}),
    ]).await;
    assert_message_items(&events, &["first 🌍", "中", "okay"]);
    let output = events.last().unwrap()["response"]["output"]
        .as_array()
        .unwrap();
    assert_eq!(output.len(), 5);
    for (index, kind) in [(3, "function_call"), (4, "function_call_output")] {
        assert_eq!(output[index]["type"], kind);
        let frames: Vec<_> = events
            .iter()
            .filter(|event| event["output_index"] == index)
            .collect();
        assert_eq!(frames.len(), 2);
        assert!(frames.iter().all(|frame| frame["item"] == output[index]));
    }
    assert!(
        events
            .iter()
            .filter_map(|e| e["output_index"].as_u64())
            .is_sorted()
    );
}

#[tokio::test]
async fn invalid_boundaries_do_not_emit_partial_utf8_or_complete_a_stream() {
    for protocol in BOTH {
        for invalid in [
            json!([1]),
            json!([4, 0]),
            json!([50]),
            json!([-1]),
            json!("bad"),
        ] {
            let events = frames(protocol, [json!({"delta":"🌍", "segment_ends":invalid})]).await;
            assert!(chunks(&events).is_empty());
            assert!(!completed(&events));
        }
    }
}

#[tokio::test]
async fn empty_boundaries_create_no_phantom_narrations() {
    let events = frames(
        Protocol::Responses,
        [
            json!({"delta":"starting","segment_ends":[0,0]}),
            json!({"status":"completed","narration":["starting"],"text":"","segment_ends":[0,0]}),
        ],
    )
    .await;
    assert_message_items(&events, &["starting", ""]);
}

#[tokio::test]
async fn failed_and_cancelled_turns_never_emit_success_or_a_private_partial_reply() {
    for (status, kind) in [
        ("failed", "response.failed"),
        ("cancelled", "response.incomplete"),
    ] {
        let state = json!({"status":status,"text":"sensitive partial text","usage":{"prompt_tokens":23,"completion_tokens":1,"total_tokens":24}});
        let chat = frames(Protocol::Chat, [state.clone()]).await;
        assert!(!completed(&chat));
        assert_eq!(chat.last().unwrap()["error"]["code"], "server_error");
        let response = frames(Protocol::Responses, [state]).await;
        assert!(!completed(&response));
        assert_eq!(response[0]["response"]["usage"], Value::Null);
        let last = response.last().unwrap();
        assert_eq!(last["type"], kind);
        assert_eq!(last["response"]["status"], status);
        assert_eq!(last["response"]["usage"]["input_tokens"], 23);
        assert_eq!(last["response"]["error"].is_object(), status == "failed");
        assert_eq!(last["response"]["output"], json!([]));
        assert!(
            !json!([chat, response])
                .to_string()
                .contains("sensitive partial text")
        );
    }
}

#[tokio::test]
async fn the_committed_message_sequence_fills_gaps_without_rewriting_live_items() {
    let output = frames(
        Protocol::Responses,
        [
            json!({"delta":"chec"}),
            json!({"gap":true,"delta":"unguarded tail"}),
            json!({"status":"completed","narration":["checking","done"],"text":"ready"}),
        ],
    )
    .await;
    assert_eq!(chunks(&output), ["chec", "king", "done", "ready"]);
    assert_message_items(&output, &["checking", "done", "ready"]);
    for narration in [json!([]), json!(["replacement"])] {
        let refused = frames(
            Protocol::Responses,
            [
                json!({"delta":"checking","segment_ends":[8]}),
                json!({"status":"completed","narration":narration,"text":"finish"}),
            ],
        )
        .await;
        assert!(!completed(&refused));
        assert_eq!(refused.last().unwrap()["type"], "error");
        assert_eq!(chunks(&refused), ["checking"]);
    }
}
