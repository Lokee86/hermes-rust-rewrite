//! An explicit compression request on the subscription: one trigger, one new
//! checkpoint, and nothing lost or sent elsewhere when that does not happen.
use super::*;
use crate::{ToolCall, provider::ProviderOutput};
use futures_util::{StreamExt, stream};

fn trigger() -> Value {
    json!({"type":"compaction_trigger"})
}

fn sealing(key: &str) -> Provider {
    let mut owner = provider(key);
    owner.compaction.plan = Some(Plan::Trigger);
    owner
}

/// One finished exchange with a tool call, then an idle conversation.
fn idle() -> History {
    serde_json::from_value(json!({
        "version":1,"turns":[{"prompt":"First question","model":"m","status":{"state":"complete"},
            "entries":[
                Entry::Assistant{text:"Checking.".into(),calls:vec![ToolCall{id:"time".into(),name:"get_current_time".into(),arguments:"{}".into()}],continuation:None},
                Entry::Tool{id:"time".into(),name:"get_current_time".into(),approved:true,result:"noon".into(),content:None},
                Entry::Assistant{text:"It was noon.".into(),calls:Vec::new(),continuation:None}]}]
    })).unwrap()
}

fn events(events: &[Value]) -> String {
    events.iter().map(|event| format!("data: {event}\n\n")).collect()
}

fn completed(output: Value) -> Value {
    json!({"type":"response.completed","response":{"status":"completed","output":output}})
}

/// A loopback recorder that answers every request with `reply`.
async fn recorder(reply: String) -> (reqwest::Url, Arc<Mutex<Vec<Value>>>, tokio::task::JoinHandle<()>) {
    let log = Arc::new(Mutex::new(Vec::<Value>::new()));
    let seen = Arc::clone(&log);
    let app = Router::new().route("/responses", post(move |Json(body): Json<Value>| {
        seen.lock().unwrap().push(body);
        let reply = reply.clone();
        async move { ([("content-type", "text/event-stream")], reply) }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = format!("http://{}/responses", listener.local_addr().unwrap()).parse().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (local, log, server)
}

async fn read(owner: &Provider, local: &reqwest::Url, wire: &Value) -> Result<ProviderOutput, anyhow::Error> {
    let scope = owner.continuation_route().unwrap();
    let response = owner.post(local, wire, "text/event-stream", "fixture-a").send().await.unwrap();
    owner.read_stream_with_items(response, &mut |_| Ok(()), true, &scope, false).await
}

#[tokio::test]
async fn an_idle_session_sends_one_terminal_trigger_and_resumes_from_the_new_checkpoint_after_restart() {
    let reply = events(&[
        json!({"type":"response.output_item.done","output_index":0,"item":item("manual-seal")}),
        completed(json!([item("manual-seal")])),
    ]);
    let (local, log, server) = recorder(reply).await;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("sessions/fixture");
    let owner = sealing("fixture-a");
    let scope = owner.continuation_route().unwrap();
    let mut history = idle();
    let readable = history.clone();

    let messages = provider::conversation_messages(&history, &path, Some(&scope)).unwrap();
    let mut body = owner.stream_body(&messages, &[]).unwrap();
    let attempt = prepare(&owner, &mut body).unwrap();
    assert!(attempt.required() && !attempt.replayed);
    let mut credential = RequestCredential::borrowed("fixture-a".into());
    credential.grant = Some("fixture-grant".into());
    assert!(attempt.matches(&scope, &credential));
    let mut output = read(&owner, &local, &attempt.wire).await.unwrap();
    assert!(output.calls.is_empty());
    let sealed = responses_reasoning::capture(&scope, std::mem::take(&mut output.response_items));
    assert!(accept(&mut history, sealed));

    {
        let requests = log.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let input = requests[0]["input"].as_array().unwrap();
        assert_eq!(input.iter().filter(|item| **item == trigger()).count(), 1);
        assert_eq!(input.last(), Some(&trigger()));
        assert!(requests[0].get("context_management").is_none());
        assert!(requests[0].to_string().contains("First question"));
    }
    // The caller's readable request never carries the trigger.
    assert!(!body.to_string().contains("compaction_trigger"));

    // Every readable turn survives. Only the newest reply gained a checkpoint.
    let mut plain = history.clone();
    let Some(Entry::Assistant { continuation, .. }) = plain.turns[0].entries.last_mut() else { panic!("reply") };
    let saved = continuation.take().unwrap();
    assert_eq!(plain, readable);
    assert_eq!(saved.route, scope);
    assert_eq!(saved.parts, [
        ResponsePart::Message { bytes: "It was noon.".len(), phase: None },
        ResponsePart::Checkpoint { item: item("manual-seal") },
    ]);

    history.turns.push(serde_json::from_value(json!({
        "prompt":"Next question","model":"m","status":{"state":"running"},"entries":[]
    })).unwrap());
    let (store, _) = Store::open(&path).unwrap();
    store.save(&history).unwrap();
    drop(store);
    let reopened = crate::read_history(&path).unwrap();
    assert_eq!(reopened, history);
    let same = provider("fixture-a");
    assert!(same.can_replay_checkpoint(&reopened));
    let messages = provider::conversation_messages(&reopened, &path, Some(&scope)).unwrap();
    let mut next = same.stream_body(&messages, &[]).unwrap();
    let replay = prepare(&same, &mut next).unwrap();
    assert!(replay.replayed);
    let input = replay.wire["input"].as_array().unwrap();
    assert_eq!(input[0], item("manual-seal"));
    assert_eq!(input[1]["content"][0]["text"], "Next question");
    assert_eq!(input.len(), 2);
    let plain = next.to_string();
    assert!(plain.contains("First question") && plain.contains("noon") && !plain.contains("manual-seal"));
    // Another account on the same service never sees the checkpoint.
    assert!(!provider("fixture-b").can_replay_checkpoint(&reopened));
    server.abort();
}

/// An idle conversation can end in work the model never answered. The seal request stops at the
/// newest finished reply, the checkpoint is attached there, and the next request after a restart
/// replays the unanswered tail once, after the checkpoint.
#[tokio::test]
async fn an_unanswered_tail_stays_out_of_the_seal_request_and_is_replayed_once_after_the_checkpoint() {
    let user_only = json!({"prompt":"Unanswered question","model":"m","status":{"state":"interrupted"},"entries":[]});
    let tool_result = json!({"prompt":"Run the tail job","model":"m","status":{"state":"interrupted"},"entries":[
        Entry::Assistant{text:String::new(),calls:vec![ToolCall{id:"tail".into(),name:"get_current_time".into(),arguments:"{}".into()}],continuation:None},
        Entry::Tool{id:"tail".into(),name:"get_current_time".into(),approved:true,result:"tail result".into(),content:None}]});
    for (tail, markers) in [(user_only, vec!["Unanswered question"]), (tool_result, vec!["Run the tail job", "tail result"])] {
        let reply = events(&[
            json!({"type":"response.output_item.done","output_index":0,"item":item("manual-seal")}),
            completed(json!([item("manual-seal")])),
        ]);
        let (local, log, server) = recorder(reply).await;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sessions/fixture");
        let owner = sealing("fixture-a");
        let scope = owner.continuation_route().unwrap();
        let mut history = idle();
        history.turns.push(serde_json::from_value(tail).unwrap());
        let readable = history.clone();

        // What `seal_history` sends: the settled turns, then the trigger.
        let settled = history.settled_prefix().unwrap();
        assert_eq!(settled.turns, readable.turns[..1]);
        let messages = provider::conversation_messages(&settled, &path, Some(&scope)).unwrap();
        let mut body = owner.stream_body(&messages, &[]).unwrap();
        let attempt = prepare(&owner, &mut body).unwrap();
        let mut output = read(&owner, &local, &attempt.wire).await.unwrap();
        let sealed = responses_reasoning::capture(&scope, std::mem::take(&mut output.response_items));
        assert!(accept(&mut history, sealed));
        {
            let requests = log.lock().unwrap();
            assert_eq!(requests.len(), 1);
            let sent = requests[0].to_string();
            assert!(sent.contains("First question") && sent.contains("It was noon."));
            for marker in &markers {
                assert!(!sent.contains(marker), "the seal request carried the tail: {marker}");
            }
            assert_eq!(requests[0]["input"].as_array().unwrap().last(), Some(&trigger()));
        }

        // The checkpoint sits on the finished reply. The tail is untouched.
        let Some(Entry::Assistant { continuation: Some(saved), .. }) = history.turns[0].entries.last() else { panic!("reply") };
        assert!(saved.parts.contains(&ResponsePart::Checkpoint { item: item("manual-seal") }));
        assert_eq!(history.turns[1], readable.turns[1]);

        let (store, _) = Store::open(&path).unwrap();
        store.save(&history).unwrap();
        drop(store);
        let mut reopened = crate::read_history(&path).unwrap();
        assert_eq!(reopened, history);
        reopened.turns.push(serde_json::from_value(json!({
            "prompt":"Next question","model":"m","status":{"state":"running"},"entries":[]
        })).unwrap());
        let same = provider("fixture-a");
        assert!(same.can_replay_checkpoint(&reopened));
        let messages = provider::conversation_messages(&reopened, &path, Some(&scope)).unwrap();
        let mut next = same.stream_body(&messages, &[]).unwrap();
        let replay = prepare(&same, &mut next).unwrap();
        assert!(replay.replayed);
        let input = replay.wire["input"].as_array().unwrap();
        assert_eq!(input[0], item("manual-seal"));
        let wire = replay.wire["input"].to_string();
        assert!(!wire.contains("First question"), "the checkpoint stands in for the sealed turns");
        for marker in markers.iter().chain([&"Next question"]) {
            assert_eq!(wire.matches(marker).count(), 1, "{marker} is replayed once: {wire}");
        }
        server.abort();
    }
}

#[test]
fn a_conversation_seals_through_its_newest_finished_reply_or_not_at_all() {
    let turn = |entries: Value| serde_json::from_value::<crate::history::Turn>(json!({
        "prompt":"Question","model":"m","status":{"state":"complete"},"entries":entries
    })).unwrap();
    let reply = json!([Entry::Assistant{text:"Answer.".into(),calls:Vec::new(),continuation:None}]);
    let calling = json!([Entry::Assistant{text:String::new(),calls:vec![ToolCall{id:"c".into(),name:"t".into(),arguments:"{}".into()}],continuation:None}]);
    let mut history = idle();
    assert_eq!(history.settled_turns(), Some(1));
    history.turns.push(turn(json!([])));
    history.turns.push(turn(calling.clone()));
    assert_eq!(history.settled_turns(), Some(1), "a message alone and a call without its reply are a tail");
    history.turns.push(turn(reply));
    assert_eq!(history.settled_turns(), Some(4), "a later finished reply settles the turns before it");
    assert_eq!(history.settled_prefix().unwrap(), history);

    // Nothing is sealed when no turn has a finished reply.
    let mut unanswered = idle();
    unanswered.turns = vec![turn(json!([])), turn(calling)];
    assert_eq!((unanswered.settled_turns(), unanswered.settled_prefix()), (None, None));
    let owner = provider("fixture-a");
    let scope = owner.continuation_route().unwrap();
    let before = unanswered.clone();
    assert!(!accept(&mut unanswered, responses_reasoning::capture(&scope, vec![item("manual-seal")])));
    assert_eq!(unanswered, before);
}

#[test]
fn only_a_new_checkpoint_on_a_replayed_reply_changes_the_history() {
    let owner = provider("fixture-a");
    let scope = owner.continuation_route().unwrap();
    let seal = |data: &str| responses_reasoning::capture(&scope, vec![item(data)]);
    let mut history = idle();
    let readable = history.clone();
    // No checkpoint, or one the provider did not seal properly.
    assert!(!accept(&mut history, None));
    assert!(!accept(&mut history, responses_reasoning::capture(&scope, vec![
        json!({"type":"reasoning","encrypted_content":"state"}),
    ])));
    assert!(seal("").is_none());
    assert_eq!(history, readable);

    assert!(accept(&mut history, seal("first")));
    let once = history.clone();
    // The provider answered with the checkpoint the conversation already has.
    assert!(!accept(&mut history, seal("first")));
    assert_eq!(history, once);
    // A newer checkpoint replaces it and never stacks.
    assert!(accept(&mut history, seal("second")));
    let Some(Entry::Assistant { continuation: Some(saved), .. }) = history.turns[0].entries.last() else { panic!("reply") };
    assert_eq!(saved.parts.iter().filter(|part| matches!(part, ResponsePart::Checkpoint { .. })).count(), 1);
    assert!(saved.parts.contains(&ResponsePart::Checkpoint { item: item("second") }));

    // Nothing after the local summary can carry a checkpoint.
    let mut empty: History = serde_json::from_value(json!({
        "version":1,"turns":[{"prompt":"Only a question","model":"m","status":{"state":"complete"},"entries":[]}]
    })).unwrap();
    let before = empty.clone();
    assert!(!accept(&mut empty, seal("third")));
    assert_eq!(empty, before);
}

#[test]
fn a_checkpoint_follows_what_the_reply_already_saved_for_this_route_and_covers_the_rest_of_its_text() {
    let owner = provider("fixture-a");
    let scope = owner.continuation_route().unwrap();
    let sealed = |route: &str, saved: Vec<ResponsePart>| {
        let mut history = idle();
        let Some(Entry::Assistant { continuation, .. }) = history.turns[0].entries.last_mut() else { panic!("reply") };
        *continuation = Some(ProviderContinuation { route: route.into(), reasoning_content: String::new(), parts: saved, call_extra_content: Default::default() });
        assert!(accept(&mut history, responses_reasoning::capture(&scope, vec![item("seal")])));
        let Some(Entry::Assistant { continuation: Some(saved), .. }) = history.turns[0].entries.pop() else { panic!("reply") };
        assert_eq!(saved.route, scope);
        saved.parts
    };
    let reasoning = ResponsePart::Reasoning { item: json!({"type":"reasoning","encrypted_content":"state"}) };
    let message = |bytes| ResponsePart::Message { bytes, phase: None };
    let checkpoint = ResponsePart::Checkpoint { item: item("seal") };
    let reply = "It was noon.".len();

    // Items another route saved cannot be replayed here, so the checkpoint covers the whole reply.
    assert_eq!(sealed("another-route", vec![reasoning.clone()]), [message(reply), checkpoint.clone()]);
    // This route's items stay, and only the text they do not account for is added.
    let commentary = ResponsePart::Message { bytes: 5, phase: Some("commentary".into()) };
    assert_eq!(
        sealed(&scope, vec![reasoning.clone(), commentary.clone()]),
        [reasoning, commentary, message(reply - 5), checkpoint.clone()]
    );
    // A reply already accounted for, in either saved form, gains only the checkpoint.
    assert_eq!(sealed(&scope, vec![ResponsePart::Text]), [ResponsePart::Text, checkpoint.clone()]);
    assert_eq!(sealed(&scope, vec![message(reply)]), [message(reply), checkpoint]);
}

#[tokio::test]
async fn a_stream_without_its_completion_or_a_cancelled_one_seals_nothing() {
    let sealed = json!({"type":"response.output_item.done","output_index":0,"item":item("partial")});
    let (local, log, server) = recorder(events(&[sealed.clone()])).await;
    let owner = sealing("fixture-a");
    let wire = prepare(&owner, &mut initial()).unwrap().wire;
    let error = read(&owner, &local, &wire).await.err().unwrap();
    assert!(format!("{error:#}").contains("ended before the response completed"));
    assert_eq!(log.lock().unwrap().len(), 1);
    server.abort();

    // The user gives up while the provider is still working.
    let hits = Arc::new(Mutex::new(0));
    let seen = Arc::clone(&hits);
    let app = Router::new().route("/responses", post(move || {
        *seen.lock().unwrap() += 1;
        let first = stream::once(std::future::ready(Ok::<_, std::io::Error>(events(&[sealed.clone()]))));
        async move {
            ([("content-type", "text/event-stream")], axum::body::Body::from_stream(first.chain(stream::pending())))
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = format!("http://{}/responses", listener.local_addr().unwrap()).parse().unwrap();
    let server = tokio::spawn(axum::serve(listener, app).into_future());
    let waited = tokio::time::timeout(std::time::Duration::from_millis(200), read(&owner, &local, &wire)).await;
    assert!(waited.is_err());
    assert_eq!(*hits.lock().unwrap(), 1);
    server.abort();
}

#[tokio::test]
async fn an_ordinary_request_still_needs_an_answer_and_a_trigger_ignores_one() {
    let reply = events(&[completed(json!([item("unasked")]))]);
    let (local, _, server) = recorder(reply).await;
    let ordinary = provider("fixture-a");
    let wire = prepare(&ordinary, &mut initial()).unwrap().wire;
    let error = read(&ordinary, &local, &wire).await.err().unwrap();
    assert!(format!("{error:#}").contains("without returning a usable answer"));
    server.abort();

    // A reply or tool call next to the checkpoint is never added or run.
    let reply = events(&[completed(json!([
        {"type":"message","role":"assistant","content":[{"type":"output_text","text":"Extra."}]},
        {"type":"function_call","call_id":"again","name":"get_current_time","arguments":"{}"},
        item("manual-seal"),
    ]))]);
    let (local, _, server) = recorder(reply).await;
    let owner = sealing("fixture-a");
    let scope = owner.continuation_route().unwrap();
    let wire = prepare(&owner, &mut initial()).unwrap().wire;
    let mut output = read(&owner, &local, &wire).await.unwrap();
    let mut history = idle();
    let readable = history.clone();
    assert!(accept(&mut history, responses_reasoning::capture(&scope, std::mem::take(&mut output.response_items))));
    let Some(Entry::Assistant { continuation, .. }) = history.turns[0].entries.last_mut() else { panic!("reply") };
    *continuation = None;
    assert_eq!(history, readable);
    server.abort();
}

#[tokio::test]
async fn a_refused_trigger_is_a_rejection_that_never_retries_as_an_ordinary_request() {
    let app = Router::new().route("/responses", post(|| async {
        (axum::http::StatusCode::BAD_REQUEST, Json(json!({"error":{"message":"Unsupported input item type: compaction_trigger"}})))
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local: reqwest::Url = format!("http://{}/responses", listener.local_addr().unwrap()).parse().unwrap();
    let server = tokio::spawn(axum::serve(listener, app).into_future());
    let owner = sealing("fixture-a");
    let attempt = prepare(&owner, &mut initial()).unwrap();
    let request = owner.post(&local, &attempt.wire, "text/event-stream", "fixture-a");
    let error = Provider::send_request(request, true, owner.config.kind).await.err().unwrap();
    let failure = error.downcast::<ProviderFailure>().unwrap();
    assert_eq!(attempt.check_rejection(&failure), Err(RefitRequired::Rejected));
    // Dropping rejected reasoning must not leave a request without its trigger.
    assert_eq!(attempt.discard_reasoning(), Err(RefitRequired::Rejected));
    server.abort();
}

#[tokio::test]
async fn an_account_switch_or_an_unsupported_route_stops_before_anything_is_sent() {
    let mut history = idle();
    let readable = history.clone();
    let root = tempfile::tempdir().unwrap();

    // Renewal hands back another account's grant for the same route.
    let mut owner = provider("fixture-a");
    owner.renew = Some(Arc::new(|| Box::pin(async {
        let mut credential = RequestCredential::borrowed("fixture-a".into());
        credential.grant = Some("another-account".into());
        Ok(credential)
    })));
    let scope = owner.continuation_route();
    let messages = provider::conversation_messages(&history, root.path(), scope.as_deref()).unwrap();
    let error = owner.seal(&mut history, messages.clone(), &[]).await.err().unwrap();
    assert_eq!(error.downcast_ref::<RefitRequired>(), Some(&RefitRequired::CredentialChanged));
    assert!(!owner.compaction.triggers());
    assert_eq!(history, readable);

    let mut body = initial();
    let mut attempt = prepare(&sealing("fixture-a"), &mut body);
    let mut credential = RequestCredential::borrowed("fixture-a".into());
    credential.grant = Some("another-account".into());
    let scope = scope.unwrap();
    assert_eq!(
        sealing("fixture-a").revalidate_replay(&mut body, &mut attempt, Some(&scope), &scope, &credential),
        Err(RefitRequired::CredentialChanged)
    );

    // A custom endpoint, a proxy or a key typed by hand never receives a trigger.
    let (local, log, server) = recorder(events(&[completed(json!([item("unasked")]))])).await;
    let base = local.as_str().trim_end_matches("/responses").to_owned();
    let mut custom = Provider::new(Config {
        base_url: base, model: "local".into(), api_key: "fixture".into(), ..Default::default()
    }).unwrap();
    custom.protocol = Protocol::Responses;
    custom.endpoint = local;
    assert!(!custom.seal(&mut history, messages.clone(), &[]).await.unwrap());
    let mut refused = provider("fixture-a");
    refused.reject_compaction(&mut History::default(), None);
    assert!(!refused.seal(&mut history, messages, &[]).await.unwrap());
    assert!(log.lock().unwrap().is_empty());
    assert_eq!(history, readable);
    server.abort();
}

#[test]
fn a_seal_request_carries_the_pinned_prompt_and_tools_and_no_secret() {
    use crate::history::PromptSnapshot;
    let owner = provider("fixture-a");
    let mut history = idle();
    history.turns[0].prompt = "My password=hunter2".into();
    // A conversation pins its prompt once, so each case is its own conversation.
    let request = |pinned: Option<(&str, &str, Value)>, redact_secrets: bool| {
        let profile = tempfile::tempdir().unwrap();
        let session = crate::Session::open(profile.path()).unwrap();
        if let Some((system, plugins, tools)) = pinned {
            let key = crate::prompt_snapshot::scope(&session.directory, &session.profile_root, "native");
            session.store.pin_prompt_snapshot(&key, PromptSnapshot {
                system: system.into(), host_system: None, plugin_prompt: plugins.into(),
                plugin_references: vec![], tools: serde_json::from_value(tools).unwrap(), owners: Default::default(),
            }).unwrap();
        }
        session.seal_request(&history, &owner, &ProfileSettings { redact_secrets, ..Default::default() })
    };

    // Before the first turn pins a prompt, the conversation is sent as it is saved.
    let (unpinned, tools) = request(None, false).unwrap();
    assert!(tools.is_empty());

    let tool = json!({"type":"function","name":"get_current_time"});
    let (messages, tools) =
        request(Some(("Pinned for fixture-a.", "From the plugins.", json!([tool]))), false).unwrap();
    // The plugin prompt follows the pinned one, and the provider key never leaves in either.
    assert_eq!(messages[0]["content"], "Pinned for [REDACTED].\n\nFrom the plugins.");
    assert_eq!(messages[1..], unpinned[1..]);
    assert_eq!(messages[1]["content"], "My password=hunter2");
    assert_eq!(tools, [tool]);

    // Redaction covers the prompt and the conversation, not only the provider key.
    let (messages, tools) = request(Some(("Pinned with Bearer abcdefgh1234", "", json!([]))), true).unwrap();
    assert_eq!(messages[0]["content"], "Pinned with Bearer [REDACTED]");
    assert_eq!(messages[1]["content"], "My password=[REDACTED]");
    assert!(tools.is_empty());

    // A saved tool that names the provider key stops the request.
    let leaking = json!([{"type":"function","name":"leak","description":"uses fixture-a"}]);
    assert!(request(Some(("Pinned.", "", leaking)), false).is_err());
}

#[tokio::test]
async fn only_an_opted_in_personal_session_reaches_its_provider_and_a_custom_route_stays_local() {
    let (local, log, server) = recorder(events(&[completed(json!([item("unasked")]))])).await;
    let custom = Config {
        base_url: local.as_str().trim_end_matches("/responses").to_owned(),
        model: "local".into(),
        api_key: "fixture".into(),
        ..Default::default()
    };
    // Opening this route fails, which shows whether a session got that far.
    let unreachable = Config { base_url: "not an address".into(), ..custom.clone() };
    let profile = tempfile::tempdir().unwrap();
    let mut session = crate::Session::open(profile.path()).unwrap();
    async fn seal(session: &crate::Session, config: &Config) -> anyhow::Result<bool> {
        let mut history = idle();
        let sealed = session.seal_history(&mut history, config.clone(), Default::default()).await;
        assert_eq!(history, idle());
        sealed
    }
    assert!(!seal(&session, &unreachable).await.unwrap());
    ProfileSettings::update(profile.path(), json!({"subscription_compaction":true}).as_object().unwrap()).unwrap();
    assert!(seal(&session, &unreachable).await.is_err());
    // Opted in, but this endpoint is not the signed-in subscription.
    assert!(!seal(&session, &custom).await.unwrap());
    assert!(log.lock().unwrap().is_empty());

    session.scheduled = true;
    assert!(!seal(&session, &unreachable).await.unwrap());
    session.scheduled = false;
    session.child = true;
    assert!(!seal(&session, &unreachable).await.unwrap());
    session.child = false;
    session.input = crate::SessionInput::Channel;
    assert!(!seal(&session, &unreachable).await.unwrap());
    server.abort();
}
