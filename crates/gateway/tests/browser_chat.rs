//! Exercise the shipped page in an isolated browser against a loopback gateway fixture.
mod browser;
use axum::{
    Json, Router,
    extract::{OriginalUri, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Log {
    created: usize,
    submissions: Vec<Value>,
    tools: usize,
    settled: bool,
}
type Fixture = Arc<Mutex<Log>>;

fn receipt(done: bool) -> Value {
    json!({"ref":{"session_id":"chat"},"admission_id":"turn-1",
        "status":if done {"terminal"} else {"started"},
        "outcome":if done {"complete"} else {""}})
}

async fn send(State(state): State<Fixture>, Json(body): Json<Value>) -> Response {
    let mut log = state.lock().unwrap();
    log.submissions.push(body);
    if log.submissions.len() == 1 {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    let mut admitted = receipt(false);
    if log.submissions.len() == 3 {
        admitted["admission_id"] = json!("retired");
    }
    if log.submissions.len() == 4 {
        admitted["admission_id"] = json!("unknown-1");
        admitted["status"] = json!("unknown");
    }
    if log.submissions.len() == 5 {
        return StatusCode::FORBIDDEN.into_response();
    }
    if log.submissions.len() == 6 {
        admitted["admission_id"] = json!("withdrawn");
    }
    (StatusCode::ACCEPTED, Json(admitted)).into_response()
}

// Close each stream after one batch. The second connection has missed the replay
// window. The final receipt is available only via a read of the admitted run.
async fn events(State(state): State<Fixture>, OriginalUri(uri): OriginalUri) -> Response {
    let mut log = state.lock().unwrap();
    let frames = match uri.query() {
        None => {
            log.tools += 1;
            "id: one\nevent: message.delta\ndata: {\"delta\":\"streaming\"}\n\n\
             id: steer\nevent: message.correction\ndata: {\"payload\":{\"text\":\"redirect\"}}\n\n\
             id: reply\nevent: message.delta\ndata: {\"delta\":\"continued\"}\n\n\
             id: two\nevent: tool.completed\ndata: {\"tool_id\":\"call\",\"tool\":\"echo\",\"preview\":\"preview\"}\n\n"
        }
        Some("cursor=two") => {
            log.settled = true;
            "id: three\nevent: run.snapshot\ndata: {\"messages\":[{\"role\":\"user\",\"text\":\"try echo\"},{\"role\":\"user\",\"text\":\"redirect\"},{\"role\":\"assistant\",\"text\":\"after gap\"}]}\n\n"
        }
        _ => return StatusCode::BAD_REQUEST.into_response(),
    };
    ([(header::CONTENT_TYPE, "text/event-stream")], frames).into_response()
}

async fn history(State(state): State<Fixture>, OriginalUri(uri): OriginalUri) -> Json<Value> {
    let older = uri
        .query()
        .unwrap_or_default()
        .contains("before_cursor=previous");
    let rows = if older {
        json!([{"role":"user","content":"oldest"}])
    } else if state.lock().unwrap().submissions.len() >= 4 {
        json!([{"role":"assistant","content":"stored answer"},
            {"role":"tool","turn_id":"unknown-1","content":"saved partial result"}])
    } else if state.lock().unwrap().settled {
        json!([{"role":"user","content":"try echo"},{"role":"tool","content":"echo output"},
            {"role":"assistant","content":"stored answer"}])
    } else if state.lock().unwrap().tools > 0 {
        json!([{"role":"user","turn_id":"turn-1","content":"try echo"}])
    } else {
        json!([])
    };
    Json(json!({"session_id":"chat","messages":rows,
        "pagination":{"has_more":!older,"next_cursor":"previous"}}))
}

const CHECKS: &str = r#"
  const type = value => { el('prompt').value = value; el('prompt').dispatchEvent(new Event('input')); };
  const messages = () => el('messages').textContent;
  const live = () => el('live').textContent;
  await wait('history list', () => known.has('other') && !el('new').hidden);
  el('new').click();
  await wait('create', () => selected?.id === 'chat');
  type('try echo');
  const send = el('send');
  // A fast loopback failure can re-enable Send before Chromium updates focus.
  const originalFetch = window.fetch;
  let resume;
  const held = new Promise(resolve => { resume = resolve; });
  window.fetch = async (...args) => {
    const response = await originalFetch(...args);
    if (response.status === 503) await held;
    return response;
  };
  send.focus();
  send.click();
  send.click();
  await new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
  if (document.activeElement !== send) throw Error('send lost focus while pending');
  if (send.getAttribute('aria-disabled') !== 'true') throw Error('pending send still available');
  window.fetch = originalFetch;
  resume();
  await wait('retry', () => send.textContent === 'Retry' && !send.hasAttribute('aria-disabled'));
  if (document.activeElement !== send || send.disabled) throw Error('retry lost focus');
  const notice = new MutationObserver(() => {});
  notice.observe(el('receipt'), {childList:true, characterData:true, subtree:true});
  type('try echo');
  if (notice.takeRecords().length) throw Error('unchanged status repeated');
  notice.disconnect();
  known.get('other').click();
  known.get('chat').click();
  if (el('prompt').value !== 'try echo') throw Error('draft lost');
  send.focus();
  send.click();
  await wait('delta and tool', () => live().includes('streaming') && live().includes('preview'));
  if (document.activeElement !== el('prompt')) throw Error('confirmed retry did not return to draft');
  if (!live().includes('You · redirect') || !live().includes('continued')) throw Error('missing steer');
  known.get('other').click();
  known.get('chat').click();
  await wait('history loaded', () => !selected.loading);
  if (messages().includes('try echo')) throw Error('duplicate prompt');
  el('prompt').focus();
  type('next draft');
  await wait('gap', () => live().includes('after gap') && !live().includes('streaming'));
  if (!live().includes('redirect')) throw Error('lost steer on snapshot');
  await wait('terminal', () => el('receipt').textContent.includes('turn-1') && messages().includes('stored answer'));
  if (live() || !messages().includes('echo output') || el('prompt').value !== 'next draft') throw Error('reconcile');
  if (document.activeElement !== el('prompt')) throw Error('lost focus');
  el('earlier').click();
  await wait('paging', () => messages().includes('oldest') && messages().includes('stored answer'));
  send.focus();
  send.click();
  el('refresh').focus();
  await wait('admitted', () => el('prompt').value === '');
  if (document.activeElement !== el('refresh')) throw Error('admission stole focus');
  type('keep me');
  await wait('retired', () => el('receipt').textContent.includes('Receipt unavailable') && !el('send').disabled);
  if (el('prompt').value !== 'keep me' || !live().includes('next draft')) throw Error('retired draft lost');
  await wait('restored', () => messages().includes('stored answer') && !messages().includes('oldest'));
  el('send').click();
  await wait('unknown', () => el('receipt').textContent.includes('Outcome unknown') && !selected.loading);
  if (!live().includes('keep me')) throw Error('unsaved turn lost');
  if (!messages().includes('saved partial result')) throw Error('partial history hidden');
  type('denied');
  send.focus();
  send.click();
  el('refresh').focus();
  await wait('denied', () => el('receipt').textContent.includes('Sending unavailable'));
  if (document.activeElement !== el('refresh')) throw Error('error stole focus');
  if (el('prompt').value !== 'denied' || !messages().includes('stored answer')) throw Error('draft cleared');
  type('new work');
  el('send').click();
  await wait('observing', () => el('prompt').value === '');
  type('draft during stream');
  await wait('forbidden lookup', () => el('receipt').textContent.includes('withdrawn') && !el('send').disabled);
  if (el('prompt').value !== 'draft during stream' || !live().includes('new work')) throw Error('recovery blocked');
"#;

async fn exercise(prefix: &str) {
    let state = Fixture::default();
    let routes = Router::new()
        .route(
            "/api/sessions",
            get(|| async { Json(json!({"sessions":[{"id":"other","title":"Other"}],"total":1})) })
                .post(
                    |State(state): State<Fixture>, headers: HeaderMap| async move {
                        if !headers.contains_key("idempotency-key") {
                            return StatusCode::BAD_REQUEST.into_response();
                        }
                        state.lock().unwrap().created += 1;
                        Json(json!({"id":"chat","title":"Fixture"})).into_response()
                    },
                ),
        )
        .route("/api/sessions/chat/messages", get(history))
        .route("/api/sessions/chat/runs", post(send))
        .route("/api/sessions/chat/runs/turn-1/events", get(events))
        .route(
            "/api/sessions/chat/runs/withdrawn",
            get(|| async { StatusCode::FORBIDDEN }),
        )
        .route(
            "/api/sessions/chat/runs/turn-1",
            get(|State(state): State<Fixture>| async move {
                Json(json!({"receipt":receipt(state.lock().unwrap().settled)}))
            }),
        )
        .with_state(state.clone());
    let member = routes.clone().route(
        "/api/auth/me",
        get(|| async { Json(json!({"user_id":"reader","member_id":"member"})) }),
    );
    browser::run(
        prefix,
        member,
        r#"
      await wait('member', () => known.has('other'));
      known.get('other').click();
      await wait('loaded', () => !selected.loading);
      if (!el('compose').hidden || !el('new').hidden) throw Error('read only');
    "#,
    )
    .await;
    let operator = routes.route(
        "/api/auth/me",
        get(|| async { Json(json!({"user_id":"operator"})) }),
    );
    browser::run(prefix, operator, CHECKS).await;
    let log = state.lock().unwrap();
    assert_eq!((log.created, log.tools, log.submissions.len()), (1, 1, 6));
    assert_eq!(log.submissions[0], log.submissions[1]);
    assert_eq!(log.submissions[2]["text"], "next draft");
    assert_ne!(
        log.submissions[2]["submission_id"],
        log.submissions[1]["submission_id"]
    );
    assert_eq!(log.submissions[1]["text"], "try echo");
    assert!(
        log.submissions[1]["submission_id"]
            .as_str()
            .is_some_and(|s| !s.is_empty())
    );
}

#[tokio::test]
#[ignore = "set MERCURY_TEST_CHROME to a Chromium executable"]
async fn more_conversations_keeps_keyboard_focus_across_retries_and_overlapping_pages() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    for prefix in ["", "/mercury"] {
        let requests = Arc::new(AtomicUsize::new(0));
        let seen = requests.clone();
        let routes = Router::new().route("/api/sessions", get(move |OriginalUri(uri): OriginalUri| {
            let attempt = seen.fetch_add(1, Ordering::SeqCst);
            async move {
                let offset = uri.query().unwrap_or_default().split('&').find_map(|p| p.strip_prefix("offset="));
                let ids: &[&str] = match (attempt, offset) {
                    (0, Some("0")) => &["a", "b"],
                    (1, Some("2")) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
                    (2, Some("2")) => &["b", "c", "d"],
                    (3, Some("5")) => &["e"],
                    (4, Some("6")) => &[],
                    _ => return StatusCode::BAD_REQUEST.into_response(),
                };
                let sessions: Vec<_> = ids.iter().map(|id| json!({"id":id,"title":id})).collect();
                Json(json!({"sessions":sessions,"total":7})).into_response()
            }
        }));
        browser::run(prefix, routes, r#"
          const more = el('more');
          const ready = () => !more.hasAttribute('aria-disabled');
          await wait('first page', () => known.has('b') && ready());
          more.focus();
          more.click();
          more.click();
          if (ready() || document.activeElement !== more) throw Error('focus during lookup');
          await wait('retry available', () => ready() && el('notice').textContent.includes('Could not load'));
          if (document.activeElement !== more) throw Error('lost retry focus');
          more.click();
          await wait('overlap', () => known.has('d') && ready());
          if (document.activeElement !== known.get('c') || known.size !== 4) throw Error('first new chat');
          more.focus();
          more.click();
          el('refresh').focus();
          await wait('moved away', () => known.has('e') && ready());
          if (document.activeElement !== el('refresh')) throw Error('stole focus');
          more.focus();
          more.click();
          await wait('end', () => more.hidden && ready());
          if (document.activeElement !== known.get('e') || selected) throw Error('empty final page');
        "#).await;
        assert_eq!(requests.load(Ordering::SeqCst), 5);
    }
}

#[tokio::test]
#[ignore = "set MERCURY_TEST_CHROME to a Chromium executable"]
async fn browser_chat_reconciles_a_missed_stream_without_repeating_work() {
    exercise("").await;
    exercise("/mercury").await;
}
