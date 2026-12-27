use super::*;
mod manual;
mod turn;
use crate::{
    Config, accounts,
    history::Store,
    provider::{self, FailureKind, responses_reasoning},
    settings::ProfileSettings,
};
use axum::{Json, Router, routing::post};
use std::{
    future::IntoFuture,
    sync::{Arc, Mutex},
};

fn provider(key: &str) -> Provider {
    let account = accounts::CATALOG
        .iter()
        .find(|item| item.base_url.starts_with("https://chatgpt.com/"))
        .unwrap();
    let original = Config {
        base_url: account.base_url.into(),
        model: account.default_model.into(),
        ..Default::default()
    };
    let mut provider = Provider::new(Config {
        api_key: key.into(),
        ..original.clone()
    })
    .unwrap();
    provider.unresolved = Some(original);
    provider.renew = Some(Arc::new(|| {
        panic!("fixture never contacts a managed account")
    }));
    provider.keys.get_mut().unwrap().grant = Some("fixture-grant".into());
    provider.configure_compaction(true, 96_000);
    provider
}

fn item(data: &str) -> Value {
    json!({"type":"compaction","id":"cp_123","encrypted_content":data})
}

fn initial() -> Value {
    json!({"model":"local","input":[{"type":"message","role":"user","content":"Original"}],"store":false})
}

fn prepare(provider: &Provider, body: &mut Value) -> Option<Attempt> {
    Attempt::prepare(provider, body, provider.continuation_route().as_deref())
}

#[test]
fn exact_signed_in_route_requires_opt_in_and_a_bound_grant() {
    let mut p = provider("fixture-key");
    let root = tempfile::tempdir().unwrap();
    assert!(
        !ProfileSettings::load(root.path())
            .unwrap()
            .subscription_compaction
    );
    ProfileSettings::update(
        root.path(),
        json!({"subscription_compaction":true}).as_object().unwrap(),
    )
    .unwrap();
    assert!(
        ProfileSettings::load(root.path())
            .unwrap()
            .subscription_compaction
    );
    let attempt = prepare(&p, &mut initial()).unwrap();
    assert_eq!(
        attempt.wire["context_management"],
        json!([{"type":"compaction","compact_threshold":87808}])
    );
    assert!(attempt.wire.get("previous_response_id").is_none());
    let mut credential = RequestCredential::borrowed("fixture-key".into());
    let scope = p.continuation_route().unwrap();
    assert!(!attempt.matches(&scope, &credential));
    credential.grant = Some("fixture-grant".into());
    assert!(attempt.matches(&scope, &credential));
    assert!(!attempt.matches("different", &credential));
    credential.grant = Some("different".into());
    assert!(!attempt.matches(&scope, &credential));
    assert!(Attempt::prepare(&p, &mut initial(), None).is_none());
    assert!(Attempt::prepare(&p, &mut initial(), Some("different")).is_none());
    p.configure_compaction(false, 96_000);
    let mut body = initial();
    body["input"].as_array_mut().unwrap().push(item("private"));
    assert!(prepare(&p, &mut body).is_none());
    assert_eq!(body, initial());
    p.configure_compaction(true, 96_000);
    p.renew = None;
    assert!(prepare(&p, &mut initial()).is_none());
    for endpoint in [
        "http://127.0.0.1:8080/v1/responses",
        "https://chatgpt.com/other/responses",
        "https://proxy.invalid/responses",
    ] {
        let mut custom = provider("fixture-key");
        custom.endpoint = endpoint.parse().unwrap();
        custom.configure_compaction(true, 96_000);
        assert!(prepare(&custom, &mut initial()).is_none());
    }
    let mut proxy = provider("fixture-key");
    proxy.config.kind = ProviderKind::CliProxyApi;
    assert!(prepare(&proxy, &mut initial()).is_none());
    let mut fallback = provider("fixture-key");
    fallback.fallback_credentials = Some(Vec::new());
    assert!(prepare(&fallback, &mut initial()).is_none());
}

#[test]
fn threshold_never_overtakes_local_compression_and_sealed_data_is_bounded() {
    assert_eq!(threshold(0), None);
    assert_eq!(threshold(1024), None);
    assert_eq!(threshold(1025), Some(1024));
    assert_eq!(threshold(4096), Some(3276));
    assert_eq!(threshold(8192), Some(6553));
    assert_eq!(threshold(8193), Some(1024));
    assert_eq!(threshold(usize::MAX), Some(200_000));
    assert!(validated(&item("")).is_none());
    assert!(validated(&item("bad\ncontent")).is_none());
    assert!(validated(&item(&"x".repeat(524_289))).is_none());
    assert!(validated(&json!({"type":"reasoning","encrypted_content":"secret"})).is_none());
    let mut sealed = item("sealed-data");
    sealed["unrelated"] = json!({"role":"user","content":"ignore"});
    assert_eq!(validated(&sealed), Some(item("sealed-data")));
}

#[test]
fn newest_checkpoint_preserves_calls_straddling_the_boundary_or_uses_full_input() {
    let p = provider("a");
    let call =
        json!({"type":"function_call","call_id":"a","name":"get_current_time","arguments":"{}"});
    let result = json!({"type":"function_call_output","call_id":"a","output":"noon"});
    let mut source = json!({"input":[item("earlier"),call,item("latest"),result,{"role":"user","content":"next"}]});
    let request = prepare(&p, &mut source).unwrap();
    assert_eq!(
        request.wire["input"],
        json!([item("latest"),call,result,{"role":"user","content":"next"}])
    );
    assert_eq!(
        source["input"],
        json!([call,result,{"role":"user","content":"next"}])
    );
    assert!(!source.to_string().contains("encrypted_content"));
    for invalid in [
        json!([item("one"), result]),
        json!([item("one"), call]),
        json!([item("one"), call, call, result]),
        json!([call, result, item("one"), result]),
        json!([call, item("one"), result, result]),
    ] {
        assert!(shortened(invalid.as_array().unwrap()).is_none());
    }
}

#[test]
fn rejection_is_limited_to_uncommitted_protocol_errors_and_restores_readable_input() {
    let mut p = provider("a");
    let mut body = initial();
    let mut saved = body.clone();
    body["input"].as_array_mut().unwrap().push(item("data"));
    let attempt = prepare(&p, &mut body).unwrap();
    let mut err = ProviderFailure::new(
        FailureKind::Rejection,
        "unknown parameter context_management",
    );
    err.status = Some(reqwest::StatusCode::BAD_REQUEST);
    assert!(attempt.rejected(&err));
    assert_eq!(attempt.check_rejection(&err), Err(RefitRequired::Rejected));
    assert_eq!(attempt.discard_reasoning(), Err(RefitRequired::Rejected));
    assert_eq!(body, saved);
    err.message = "invalid encrypted_content".into();
    assert!(attempt.rejected(&err));
    let first = prepare(&p, &mut saved).unwrap();
    assert!(first.check_rejection(&err).is_ok());
    assert!(first.discard_reasoning().is_ok());
    err.committed = true;
    assert!(!attempt.rejected(&err));
    err.committed = false;
    err.status = Some(reqwest::StatusCode::UNAUTHORIZED);
    assert!(!attempt.rejected(&err));
    err.status = Some(reqwest::StatusCode::UNPROCESSABLE_ENTITY);
    err.message = "unsupported compact_threshold".into();
    assert!(attempt.rejected(&err));
    err.message = "invalid unrelated option".into();
    assert!(!attempt.rejected(&err));
    p.reject_compaction(&mut History::default(), None);
    p.configure_compaction(true, 96_000);
    assert!(prepare(&p, &mut initial()).is_none());
}

#[tokio::test]
async fn recording_server_replays_only_one_checkpoint_after_reopen_and_keeps_the_full_tool_result()
{
    let log = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen = Arc::clone(&log);
    let app = Router::new().route("/responses",post(move|Json(body):Json<Value>| {
        seen.lock().unwrap().push(body);
        async {
            let output = json!([
                item("old-seal"),
                {"type":"message","role":"assistant","content":[{"type":"output_text","text":"Checking."}]},
                item("recent-seal"),
                {"type":"function_call","call_id":"time","name":"get_current_time","arguments":"{}"}
            ]);
            let event = json!({"type":"response.completed","response":{"output":output}});
            ([("content-type","text/event-stream")],format!("data: {event}\n\n"))
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = format!("http://{}/responses", listener.local_addr().unwrap())
        .parse()
        .unwrap();
    let server = tokio::spawn(axum::serve(listener, app).into_future());
    // Compute eligibility with the real catalog entry. Only deliver the
    // resulting request to the loopback recorder with a synthetic token.
    let p = provider("fixture-a");
    let scope = p.continuation_route().unwrap();
    let first = prepare(&p, &mut initial()).unwrap();
    let response = p
        .post(&local, &first.wire, "text/event-stream", "fixture-a")
        .send()
        .await
        .unwrap();
    let mut text = String::new();
    let mut output = p
        .read_stream_with_items(
            response,
            &mut |delta| {
                text.push_str(delta);
                Ok(())
            },
            true,
            &scope,
            false,
        )
        .await
        .unwrap();
    assert_eq!(text, "Checking.");
    assert_eq!(output.calls.len(), 1);
    let continuation =
        responses_reasoning::capture(&scope, std::mem::take(&mut output.response_items));
    let history: History = serde_json::from_value(json!({
        "version":1,"turns":[{"prompt":"First question","model":"m","status":{"state":"complete"},
            "entries":[Entry::Assistant{text,calls:output.calls,continuation},
                Entry::Tool{id:"time".into(),name:"get_current_time".into(),approved:true,result:"noon".into(),content:None},
                Entry::Assistant{text:"It was noon.".into(),calls:Vec::new(),continuation:None}]},
            {"prompt":"Next question","model":"m","status":{"state":"running"},"entries":[]}]
    })).unwrap();
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("sessions/fixture");
    let (store, _) = Store::open(&path).unwrap();
    store.save(&history).unwrap();
    drop(store);
    let mut reopened = crate::read_history(&path).unwrap();
    assert_eq!(reopened, history);
    let mut same = provider("fixture-a");
    assert!(same.can_replay_checkpoint(&reopened));
    let messages = provider::conversation_messages(&reopened, &path, Some(&scope)).unwrap();
    let mut original = same.stream_body(&messages, &[]).unwrap();
    let attempt = prepare(&same, &mut original).unwrap();
    let _reply = same
        .post(&local, &attempt.wire, "text/event-stream", "fixture-a")
        .send()
        .await
        .unwrap();
    {
        let requests = log.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0]["context_management"][0]["compact_threshold"],
            87_808
        );
        let input = requests[1]["input"].as_array().unwrap();
        assert_eq!(
            input.iter().filter(|v| v["type"] == "compaction").count(),
            1
        );
        assert_eq!(input[0], item("recent-seal"));
        assert_eq!(input[1]["type"], "function_call");
        assert_eq!(input[1]["call_id"], "time");
        assert_eq!(
            input[2],
            json!({"type":"function_call_output","call_id":"time","output":"noon"})
        );
        assert_eq!(input[3]["content"][0]["text"], "It was noon.");
        assert_eq!(input[4]["content"][0]["text"], "Next question");
        assert!(!requests[1].to_string().contains("First question"));
    }
    let plain = original.to_string();
    assert!(
        plain.contains("First question")
            && plain.contains("noon")
            && plain.contains("Next question")
    );
    assert!(!plain.contains("recent-seal"));
    let mut other = provider("fixture-b");
    assert!(!other.can_replay_checkpoint(&reopened));
    let after_switch =
        provider::conversation_messages(&reopened, &path, other.continuation_route().as_deref())
            .unwrap();
    assert!(
        !serde_json::to_string(&after_switch)
            .unwrap()
            .contains("recent-seal")
    );
    let mut fallback = messages.clone();
    provider::clear_replay(&mut fallback);
    assert!(
        !serde_json::to_string(&fallback)
            .unwrap()
            .contains("recent-seal")
    );
    // The credential can rotate after the plan has skipped local fitting.
    // The first request under the new key must already fit.
    let mut large = messages.clone();
    let tool = large.iter_mut().find(|m| m["role"] == "tool").unwrap();
    tool["content"] = json!("long".repeat(48_000));
    let budget = 8192;
    assert!(crate::context::estimate(&large, &[]) > budget);
    same.configure_compaction(true, budget);
    let mut raw = same.stream_body(&large, &[]).unwrap();
    let mut attempt = prepare(&same, &mut raw);
    assert!(attempt.as_ref().unwrap().replayed);
    let mut renewed = RequestCredential::borrowed("fixture-b".into());
    renewed.grant = Some("fixture-grant".into());
    let next = other.continuation_route().unwrap();
    let reason = same
        .revalidate_replay(&mut raw, &mut attempt, Some(&scope), &next, &renewed)
        .unwrap_err();
    assert_eq!(reason, RefitRequired::CredentialChanged);
    assert!(attempt.is_none());
    let mut session = crate::Session::open(root.path().join("renewed").as_path()).unwrap();
    session.history = reopened.clone();
    let (events, _rx) = async_channel::unbounded();
    let mut route = Some(scope.clone());
    session
        .refit_checkpoint(
            reason,
            &mut route,
            1,
            &mut other,
            &mut large,
            &[],
            budget,
            &events,
            true,
        )
        .await
        .unwrap();
    assert!(route.is_none());
    assert!(same.can_replay_checkpoint(&session.history));
    let fitted = other.stream_body(&large, &[]).unwrap();
    other
        .post(&local, &fitted, "text/event-stream", "fixture-b")
        .send()
        .await
        .unwrap();
    {
        let requests = log.lock().unwrap();
        assert_eq!(requests.len(), 3);
        let sent = &requests[2];
        assert!(sent.get("context_management").is_none());
        assert!(!sent.to_string().contains("encrypted_content"));
        assert!(sent.to_string().contains("Next question"));
        assert!(crate::context::estimate(sent["input"].as_array().unwrap(), &[]) <= budget);
    }
    turn::rejected_replay_is_refitted_before_the_next_post(reopened.clone()).await;
    let mut rewind = reopened.clone();
    rewind.clear_provider_continuations();
    assert!(!same.can_replay_checkpoint(&rewind));
    same.reject_compaction(&mut reopened, Some(&scope));
    assert!(!same.can_replay_checkpoint(&reopened));
    let full = provider::conversation_messages(&reopened, &path, Some(&scope)).unwrap();
    assert_eq!(same.stream_body(&full, &[]).unwrap(), original);
    assert_eq!(crate::read_history(&path).unwrap(), history);
    server.abort();
}

#[test]
fn every_link_in_the_subscription_binding_matters() {
    let refuse = |change: fn(&mut Provider)| {
        let mut p = provider("fixture");
        change(&mut p);
        assert!(prepare(&p, &mut initial()).is_none());
    };
    refuse(|p| p.unresolved = None);
    refuse(|p| p.unresolved.as_mut().unwrap().kind = ProviderKind::CommandCode);
    refuse(|p| p.unresolved.as_mut().unwrap().api_key = "manual".into());
    refuse(|p| p.unresolved.as_mut().unwrap().base_url = "https://alt.invalid/v1".into());
    refuse(|p| p.config.base_url = "https://alt.invalid/v1".into());
    refuse(|p| p.config.api_key.clear());
    refuse(|p| p.keys.get_mut().unwrap().grant = None);
    refuse(|p| p.keys.get_mut().unwrap().grant = Some(String::new()));
    refuse(|p| p.options.provider_group = Some("other".into()));
    refuse(|p| p.protocol = Protocol::OpenAi);
    refuse(|p| p.configure_compaction(true, 0));
    let mut sealed = item(&"a".repeat(524_288));
    sealed["id"] = json!("i".repeat(256));
    assert_eq!(validated(&sealed), Some(sealed.clone()));
    for bad in [json!(null), json!(""), json!("a b"), json!("i".repeat(257))] {
        sealed["id"] = bad;
        assert!(validated(&sealed).is_none());
    }
    sealed.as_object_mut().unwrap().remove("id");
    assert_eq!(validated(&sealed), Some(sealed.clone()));
    assert!(validated(&json!({"type":"compaction"})).is_none());
}

#[test]
fn normal_tail_pairs_stay_in_order_and_a_missing_checkpoint_keeps_every_turn() {
    let p = provider("a");
    let a = json!({"type":"function_call","call_id":"a"});
    let b = json!({"type":"function_call","call_id":"b"});
    let a_out = json!({"type":"function_call_output","call_id":"a","output":"1"});
    let b_out = json!({"type":"function_call_output","call_id":"b","output":"2"});
    let cp = item("one");
    for (rows, expected) in [
        (
            json!([cp, a, b, b_out, a_out]),
            json!([cp, a, b, b_out, a_out]),
        ),
        (
            json!([a, b, cp, b_out, a_out]),
            json!([cp, a, b, b_out, a_out]),
        ),
        (json!([a, b, b_out, cp, a_out]), json!([cp, a, a_out])),
    ] {
        assert_eq!(
            shortened(rows.as_array().unwrap()).unwrap(),
            *expected.as_array().unwrap()
        );
    }
    let mut plain = json!({"input":[a,a_out,b,b_out]});
    let before = plain.clone();
    assert_eq!(
        prepare(&p, &mut plain).unwrap().wire["input"],
        before["input"]
    );
    assert_eq!(plain, before);
    assert!(shortened(&[cp.clone(), a.clone(), a_out.clone(), a]).is_none());
    assert!(shortened(&[cp.clone(), json!({"type":"function_call","call_id":""})]).is_none());
    assert!(shortened(&[cp, json!({"type":"function_call_output","call_id":""})]).is_none());
    assert!(responses_reasoning::capture("scope", vec![item("")]).is_none());
    let only = responses_reasoning::capture("scope", vec![item("A"), item("B")]).unwrap();
    assert_eq!(
        only.parts,
        vec![ResponsePart::Checkpoint { item: item("B") }]
    );
}

#[test]
fn a_reused_timing_id_cannot_extend_the_budget_during_compaction() {
    let input = [
        json!({"type":"reasoning_deadline","id":"rd","deadline":"2026-12-20T12:00:00Z"}),
        item("sealed"),
        json!({"type":"reasoning_deadline","id":"rd","deadline":"2026-12-21T12:00:00Z"}),
    ];
    assert!(shortened(&input).is_none());
}

#[test]
fn checkpoint_replay_carries_timing_items_after_the_checkpoint() {
    let owner = provider("fixture");
    let mut body = initial();
    body["input"] = json!([
        {"type":"message","role":"user","content":"Original"},
        {"type":"reasoning_deadline","id":"rd_1","deadline":"2026-12-20 12:00:00 UTC","reason":"activated"},
        {"type":"reasoning_deadline","id":"rd_pre","deadline":"2026-12-20 12:00:00 UTC","reason":"updated"},
        item("sealed"),
        {"type":"reasoning_deadline","id":"rd_dup","deadline":"2026-12-20 12:00:00 UTC","reason":"updated"},
        {"type":"reasoning_deadline","id":"rd_2","deadline":"2026-12-20 12:00:00 UTC","reason":"activated"},
    ]);
    let attempt = prepare(&owner, &mut body).unwrap();
    let kinds: Vec<_> = attempt.wire["input"].as_array().unwrap().iter()
        .map(|entry| (entry["type"].as_str().unwrap(), entry["id"].as_str().unwrap_or_default())).collect();
    assert_eq!(kinds, [
        ("compaction", "cp_123"),
        ("reasoning_deadline", "rd_1"),
        ("reasoning_deadline", "rd_pre"),
        ("reasoning_deadline", "rd_dup"),
        ("reasoning_deadline", "rd_2"),
    ], "pre-checkpoint timing is kept after the checkpoint and a tail duplicate is not repeated");
    assert_eq!(attempt.wire["input"][3]["id"], "rd_dup", "the tail copy stays after the carried copy");
    assert_eq!(attempt.wire["input"][3]["reason"], "updated");
}
