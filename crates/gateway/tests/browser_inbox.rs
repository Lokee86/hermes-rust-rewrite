//! Two isolated browser profiles create one routine and share its result on the test gateway.
mod browser;

use axum::{
    Json, Router,
    extract::{
        Path, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::HeaderMap,
    response::Response,
    routing::{get, post},
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Store {
    saved: Option<Value>,
    attempts: usize,
    empty_reads: usize,
    reads: usize,
    pages: usize,
    tickets: usize,
    runs: usize,
    chats: Vec<String>,
}

type Fixture = Arc<Mutex<Store>>;

async fn request(mut socket: WebSocket, state: Fixture) {
    let ready = json!({"method":"event","params":{"type":"gateway.ready"}});
    socket
        .send(Message::Text(ready.to_string().into()))
        .await
        .unwrap();
    let Some(Ok(Message::Text(data))) = socket.recv().await else {
        return;
    };
    let call: Value = serde_json::from_str(&data).unwrap();
    let params = &call["params"];
    let (result, delayed) = {
        let mut store = state.lock().unwrap();
        match call["method"].as_str().unwrap() {
            "inbox.list" if store.saved.is_none() => {
                store.empty_reads += 1;
                (json!({"items":[],"offset":0,"unread_count":0,"total_count":0}), false)
            }
            "inbox.list" => {
                assert_eq!(params["limit"], 50);
                let offset = params["offset"].as_u64().unwrap();
                store.pages += 1;
                if store.pages == 1 {
                    return;
                }
                let unread = store.reads == 0;
                let item = json!({"id":"item","job_id":"job","run_id":"run-1",
                    "job_name":"Daily","session_id":"result","routine_session_id":"source",
                    "output":"stored answer","preview":"delivered","unread":unread});
                // An arriving result pushes the selected row from position 50 to 51.
                let total: u64 = if unread { 50 } else { 51 };
                let items:Vec<_> = (offset..total.min(offset+50)).map(|i| {
                    if i+1 == total { item.clone() }
                    else {json!({"id":format!("other-{i}"),"job_name":"Other","preview":"saved","unread":false})}
                }).collect();
                let next = (offset + 50 < total).then_some(offset + 50);
                (
                    json!({"items":items,"unread_count":usize::from(unread),"offset":offset,"total_count":total,"next_offset":next}),
                    store.pages == 3,
                )
            }
            "inbox.read" => {
                assert_eq!(params, &json!({"id":"item","read":true}));
                store.reads += 1;
                (json!({"id":"item","unread":false}), false)
            }
            "cron.status" => {
                assert_eq!(
                    params,
                    &json!({"session_id":"result","admission_id":"run-1"})
                );
                store.runs += 1;
                (
                    json!({"run":{"job_id":"job","run_id":"run-1","status":"completed"}}),
                    false,
                )
            }
            method => panic!("unexpected {method}"),
        }
    };
    if delayed {
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    }
    let reply = json!({"jsonrpc":"2.0","id":call["id"],"result":result});
    let _ = socket.send(Message::Text(reply.to_string().into())).await;
}

async fn upgrade(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    State(state): State<Fixture>,
) -> Response {
    assert!(
        headers["sec-websocket-protocol"]
            .to_str()
            .unwrap()
            .contains("hermes-gateway-ticket.fixture-")
    );
    ws.protocols(["hermes-gateway-v1"])
        .on_upgrade(move |socket| request(socket, state))
}

async fn create(
    State(state): State<Fixture>,
    Json(draft): Json<Value>,
) -> Result<Json<Value>, axum::http::StatusCode> {
    use axum::http::StatusCode;
    if draft["schedule"] == "invalid" {
        return Err(StatusCode::BAD_REQUEST);
    }
    let id = draft["request_id"].as_str().unwrap();
    assert_eq!(id.len(), 36);
    assert_eq!(&id[14..15], "7");
    assert_eq!(draft, json!({"request_id":id,"scope":"__INBOX_SCOPE__",
        "name":"Daily","prompt":"Report","schedule":"in 5m"}));
    let first = {
        let mut store = state.lock().unwrap();
        store.attempts += 1;
        let first = store.saved.is_none();
        assert_eq!(store.saved.get_or_insert(draft.clone()), &draft);
        first
    };
    if first {
        // Published, but the client never received a successful acknowledgement.
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        return Err(StatusCode::BAD_GATEWAY);
    }
    Ok(Json(json!({"job_id":"job", "deliver":"inbox"})))
}

fn routes(state: Fixture) -> Router {
    Router::new()
        .route("/api/sessions", get(|State(state):State<Fixture>| async move {
            if state.lock().unwrap().runs > 0 {
                return Err(axum::http::StatusCode::SERVICE_UNAVAILABLE);
            }
            Ok(Json(json!({"sessions":[],"total":0})))
        }))
        .route("/api/sessions/{id}/messages", get(|Path(id):Path<String>,State(state):State<Fixture>| async move {
            state.lock().unwrap().chats.push(id.clone());
            Json(json!({"session_id":id,"messages":[{"role":"assistant","content":format!("from {id}")}],"pagination":{"has_more":false}}))
        }))
        .route("/api/auth/ws-ticket", post(|State(state):State<Fixture>| async move {
            let (ticket, pending_read) = {
                let mut store = state.lock().unwrap();
                store.tickets += 1;
                (store.tickets, store.pages == 3 && store.reads == 0)
            };
            if pending_read {
                // The retry confirmation must not cancel the pending mark-read.
                tokio::time::sleep(std::time::Duration::from_millis(400)).await;
            }
            Json(json!({"ticket":format!("fixture-{ticket}")}))
        }))
        .route("/api/webapp/inbox/routines", post(create))
        .route("/api/ws",get(upgrade))
        .with_state(state)
}

const FIRST: &str = r#"
  el('inbox').open = true;
  await wait('empty Inbox', () => el('inbox-notice').textContent === 'No results yet.');
  el('new-routine').open = true;
  const save = el('save-routine'), status = el('routine-status');
  el('routine-name').value = 'Daily';
  el('routine-prompt').value = 'Report';
  el('routine-schedule').value = 'invalid';
  save.click();
  await wait('invalid field', () => status.textContent.includes('Check the schedule'));
  if (el('routine-prompt').value !== 'Report') throw Error('lost prompt');
  el('routine-schedule').value = 'in 5m';
  save.click();
  save.click();
  if (!save.disabled || !el('routine-fields').disabled) throw Error('pending edit');
  await wait('lost reply', () => save.textContent === 'Retry creation');
  el('refresh-inbox').click();
  const rows = () => el('results').children;
  const read = () => rows().length === 51 && !rows()[50].textContent.includes('Unread');
  await wait('reconnect', () => rows().length === 50 && rows()[49].textContent.includes('Unread'));
  el('refresh-inbox').click();
  await new Promise(resolve => setTimeout(resolve, 120));
  rows()[49].click();
  save.click();
  await wait('confirmed routine', () => status.textContent.includes('Routine ID job'));
  if (el('routine-prompt').value || save.disabled) throw Error('form not reset');
  await wait('read', () => read() && el('result').textContent.includes('stored answer'));
  await new Promise(resolve => setTimeout(resolve, 800));
  if (!read()) throw Error('stale page');
  const click = label => [...el('result').querySelectorAll('button')].find(b => b.textContent === label).click();
  const show = el('result').querySelector('button');
  show.focus();
  click('Show run');
  click('Show run');
  await wait('run', () => el('result').textContent.includes('run-1 · completed'));
  if (document.activeElement !== show || show.hasAttribute('aria-disabled')) throw Error('run focus');
  click('Result conversation');
  await wait('result', () => el('messages').textContent.includes('from result'));
  const previous = rows()[0];
  el('inbox').open = true;
  await wait('refresh', () => rows()[0] !== previous && el('inbox-notice').textContent === '0 unread');
  click('Source conversation');
  await wait('source', () => el('messages').textContent.includes('from source'));
"#;

const SECOND: &str = r#"
  el('inbox').open = true;
  await wait('shared read', () => el('inbox-notice').textContent === '0 unread');
  el('refresh').click();
  await wait('expanded refresh', () => el('results').children.length === 50 && el('notice').textContent.includes('Could not load conversations'));
  // Simulate a result arriving at the top between the two page loads.
  el('results').firstElementChild.remove();
  el('older-results').focus();
  el('older-results').click();
  await wait('older', () => el('results').children.length === 51);
  if (document.activeElement !== el('results').children[50]) throw Error('older focus');
  if (el('results').textContent.includes('Unread') || el('results').textContent.split('Daily').length !== 2) throw Error('duplicate or stale result');
"#;

#[tokio::test]
#[ignore = "set MERCURY_TEST_CHROME to a Chromium executable"]
async fn browser_inbox_shares_reads_and_keeps_exact_navigation_after_drop() {
    for prefix in ["", "/mercury"] {
        let state = Fixture::default();
        browser::run(prefix, routes(state.clone()), FIRST).await;
        browser::run(prefix, routes(state.clone()), SECOND).await;
        let store = state.lock().unwrap();
        assert_eq!(store.attempts, 2);
        assert_eq!(store.empty_reads, 1);
        assert_eq!(store.reads, 1);
        assert_eq!(store.runs, 1);
        assert_eq!(store.chats, ["result", "source"]);
        assert!(store.pages >= 6);
        assert_eq!(store.tickets, store.empty_reads + store.pages + store.reads + store.runs);
    }
}
