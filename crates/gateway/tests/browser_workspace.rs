//! Exercise the shipped workspace profile choice, attachments, approvals and sign-out in a browser.
mod browser;

use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{OriginalUri, Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures_util::{StreamExt, stream};
use serde_json::{Value, json};
use std::{
    convert::Infallible,
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Default)]
struct Store {
    profile_queries: Vec<String>,
    uploads: usize,
    attached: Vec<Value>,
    submissions: Vec<Value>,
    approvals: Vec<Value>,
    clarifications: Vec<Value>,
    tickets: usize,
    completed: bool,
    completed_two: bool,
}

type Fixture = Arc<Mutex<Store>>;

fn terminal(admission: &str) -> Value {
    let text = if admission == "turn-2" {
        "denied turn finished"
    } else {
        "uploaded and approved"
    };
    json!({"status":"terminal","outcome":"complete","ref":{"session_id":"chat"},
        "admission_id":admission,"result":{"text":text}})
}

fn query_profile(uri: &OriginalUri) -> String {
    uri.0.query()
        .unwrap_or_default()
        .split('&')
        .find_map(|pair| pair.strip_prefix("profile="))
        .unwrap_or("")
        .to_owned()
}

async fn profiles() -> Json<Value> {
    Json(json!({"profiles":[
        {"name":"alpha","is_default":true,"model":"model-alpha","provider":"provider-alpha","display_name":"Alpha"},
        {"name":"beta","is_default":false,"model":"model-beta","provider":"provider-beta","display_name":"Beta"}
    ]}))
}

async fn ticket(State(state): State<Fixture>) -> Json<Value> {
    let mut store = state.lock().unwrap();
    store.tickets += 1;
    Json(json!({"ticket":format!("fixture-{}", store.tickets)}))
}

async fn upload(
    State(state): State<Fixture>,
    uri: OriginalUri,
    headers: HeaderMap,
    body: String,
) -> Json<Value> {
    assert_eq!(query_profile(&uri), "alpha");
    assert!(
        headers[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("multipart/form-data")
    );
    assert!(body.contains("name=\"file\""));
    assert!(body.contains("filename=\"notes.txt\""));
    assert!(body.contains("fixture attachment"));
    state.lock().unwrap().uploads += 1;
    Json(json!({"ok":true,"size":18,"path":"C:/fixture/uploads/web-1-notes.txt",
        "staged_upload":{"install_id":"fixture-install","profile_home":"C:/fixture/home",
            "path":"C:/fixture/uploads/web-1-notes.txt"}}))
}

async fn ws_upgrade(ws: axum::extract::ws::WebSocketUpgrade, State(state): State<Fixture>) -> Response {
    ws.protocols(["hermes-gateway-v1"])
        .on_upgrade(move |socket| ws_session(socket, state))
}

async fn ws_session(mut socket: axum::extract::ws::WebSocket, state: Fixture) {
    use axum::extract::ws::Message;
    let ready = json!({"jsonrpc":"2.0","method":"event","params":{"type":"gateway.ready"}});
    socket.send(Message::Text(ready.to_string().into())).await.unwrap();
    let Some(Ok(Message::Text(data))) = socket.recv().await else { return };
    let resume: Value = serde_json::from_str(&data).unwrap();
    assert_eq!(resume["method"], "session.resume");
    assert_eq!(resume["params"]["session_id"], "chat");
    socket
        .send(Message::Text(
            json!({"jsonrpc":"2.0","id":resume["id"],"result":{"session_id":"chat"}})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let Some(Ok(Message::Text(data))) = socket.recv().await else { return };
    let attach: Value = serde_json::from_str(&data).unwrap();
    assert_eq!(attach["method"], "file.attach");
    assert_eq!(attach["params"]["session_id"], "chat");
    assert_eq!(attach["params"]["name"], "notes.txt");
    assert_eq!(
        attach["params"]["staged_upload"],
        json!({"install_id":"fixture-install","profile_home":"C:/fixture/home",
            "path":"C:/fixture/uploads/web-1-notes.txt"})
    );
    state.lock().unwrap().attached.push(attach["params"].clone());
    socket
        .send(Message::Text(
            json!({"jsonrpc":"2.0","id":attach["id"],"result":{
                "attached":true,"uploaded":true,"name":"notes.txt",
                "path":"C:/fixture/session/attachments/notes.txt",
                "ref_text":"@file:C:/fixture/session/attachments/notes.txt"}})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    while let Some(Ok(_)) = socket.recv().await {}
}

async fn sessions(State(state): State<Fixture>, uri: OriginalUri) -> Json<Value> {
    let profile = query_profile(&uri);
    state.lock().unwrap().profile_queries.push(profile.clone());
    let rows = if profile == "beta" {
        json!([{"id":"beta-chat","title":"Beta chat"}])
    } else {
        json!([{"id":"chat","title":"Fixture"}])
    };
    let total = rows.as_array().map_or(0, Vec::len);
    Json(json!({"sessions":rows,"total":total}))
}

async fn history(State(state): State<Fixture>, Path(id): Path<String>) -> Json<Value> {
    let store = state.lock().unwrap();
    let messages = if id == "beta-chat" {
        json!([{"role":"assistant","content":"beta answer"}])
    } else if store.completed_two {
        json!([{"role":"assistant","content":"uploaded and approved"},
            {"role":"assistant","content":"denied turn finished"}])
    } else if store.completed {
        json!([{"role":"assistant","content":"uploaded and approved"}])
    } else {
        json!([])
    };
    Json(json!({"session_id":id,"messages":messages,"pagination":{"has_more":false}}))
}

async fn create(headers: HeaderMap, Json(body): Json<Value>) -> Json<Value> {
    assert!(headers.contains_key("idempotency-key"));
    assert_eq!(body, json!({"title":"New conversation"}));
    Json(json!({"id":"chat","title":"Fixture"}))
}

async fn submit(State(state): State<Fixture>, Json(body): Json<Value>) -> Json<Value> {
    let admission = if body["text"] == "second turn" { "turn-2" } else { "turn-1" };
    state.lock().unwrap().submissions.push(body);
    Json(json!({"ref":{"session_id":"chat"},"admission_id":admission,"status":"started","outcome":""}))
}

async fn run_snapshot(State(state): State<Fixture>, Path(admission): Path<String>) -> Json<Value> {
    let store = state.lock().unwrap();
    let done = match admission.as_str() {
        "turn-1" => store.completed,
        "turn-2" => store.completed_two,
        _ => false,
    };
    if done {
        Json(json!({"receipt":terminal(&admission)}))
    } else {
        Json(json!({"receipt":{"status":"started","ref":{"session_id":"chat"},"admission_id":admission}}))
    }
}

async fn events(State(state): State<Fixture>, OriginalUri(uri): OriginalUri) -> Response {
    let query = uri.query().unwrap_or_default().to_owned();
    let body = if query.contains("cursor=clarify-1") {
        for _ in 0..750 {
            if !state.lock().unwrap().clarifications.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        {
            let mut store = state.lock().unwrap();
            assert_eq!(store.clarifications.len(), 1);
            store.completed = true;
        }
        format!(
            "id: settle-ask\nevent: clarify.settled\ndata: {}\n\n\
             id: reply\nevent: message.delta\ndata: {}\n\n\
             id: done\nevent: run.completed\ndata: {}\n\n",
            json!({"type":"clarify.settled","payload":{"request_id":"ask-1","prompt_id":"ask-1","status":"resolved"}}),
            json!({"type":"message.delta","delta":"uploaded and approved"}),
            json!({"type":"run.completed","status":"completed","receipt":terminal("turn-1")})
        )
    } else if query.contains("cursor=approval-1") {
        for _ in 0..750 {
            if !state.lock().unwrap().approvals.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        {
            let store = state.lock().unwrap();
            assert_eq!(store.approvals[0], json!({"choice":"once","execution_generation":7}));
        }
        format!(
            "id: settle-approval\nevent: approval.settled\ndata: {}\n\n\
             id: clarify-1\nevent: clarify.request\ndata: {}\n\n",
            json!({"type":"approval.settled","payload":{"request_id":"prompt-1","prompt_id":"prompt-1","status":"resolved"}}),
            json!({"type":"clarify.request","request_id":"ask-1","payload":{"kind":"clarification",
                "request_id":"ask-1","execution_generation":7,"question":"Which colour?","choices":[]}})
        )
    } else {
        format!(
            "id: approval-1\nevent: approval.request\ndata: {}\n\n",
            json!({"type":"approval.request","request_id":"prompt-1","payload":{"kind":"approval",
                "prompt_id":"prompt-1","request_id":"prompt-1","execution_generation":7,
                "tool_name":"terminal","command":"echo fixture",
                "description":"Approve this Rust tool call once?","choices":["once","deny"]}})
        )
    };
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        body,
    )
        .into_response()
}

async fn events_two(State(state): State<Fixture>, OriginalUri(uri): OriginalUri) -> Response {
    let query = uri.query().unwrap_or_default().to_owned();
    if query.contains("cursor=snapshot-1") {
        for _ in 0..750 {
            if state.lock().unwrap().approvals.len() >= 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        {
            let mut store = state.lock().unwrap();
            assert_eq!(store.approvals[1], json!({"choice":"deny","execution_generation":8}));
            store.completed_two = true;
        }
        let body = format!(
            "id: done-two\nevent: run.completed\ndata: {}\n\n",
            json!({"type":"run.completed","status":"completed","receipt":terminal("turn-2")})
        );
        return ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response();
    }
    let snapshot = json!({"type":"run.snapshot","messages":[{"role":"user","text":"second turn"}],
        "pending_controls":[{"kind":"approval","prompt_id":"prompt-2","request_id":"prompt-2",
            "execution_generation":8,"tool_name":"terminal","command":"echo snapshot",
            "description":"Approve this Rust tool call once?","choices":["once","deny"]}]});
    let body = format!("id: snapshot-1\nevent: run.snapshot\ndata: {snapshot}\n\n");
    ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
}

async fn approval(State(state): State<Fixture>, Json(body): Json<Value>) -> Json<Value> {
    state.lock().unwrap().approvals.push(body);
    Json(json!({"status":"resolved"}))
}

async fn clarification(State(state): State<Fixture>, Json(body): Json<Value>) -> Json<Value> {
    state.lock().unwrap().clarifications.push(body);
    Json(json!({"status":"resolved"}))
}

fn routes(state: Fixture) -> Router {
    Router::new()
        .route("/api/profiles", get(profiles))
        .route("/api/auth/me", get(|| async { Json(json!({"user_id":"owner"})) }))
        .route("/api/auth/ws-ticket", post(ticket))
        .route("/api/chat/file-upload", post(upload))
        .route("/api/ws", get(ws_upgrade))
        .route("/api/sessions", get(sessions).post(create))
        .route("/api/sessions/{id}/messages", get(history))
        .route("/api/sessions/chat/runs", post(submit))
        .route("/api/sessions/chat/runs/{admission}", get(run_snapshot))
        .route("/api/sessions/chat/runs/turn-1/events", get(events))
        .route("/api/sessions/chat/runs/turn-2/events", get(events_two))
        .route(
            "/api/sessions/chat/runs/turn-1/approvals/prompt-1",
            post(approval),
        )
        .route(
            "/api/sessions/chat/runs/turn-2/approvals/prompt-2",
            post(approval),
        )
        .route(
            "/api/sessions/chat/runs/turn-1/clarifications/ask-1",
            post(clarification),
        )
        .with_state(state)
}

const CHECKS: &str = r#"
  const names = () => [...el('profile').options].map(option => option.value).join(',');
  const buttons = () => [...el('controls').querySelectorAll('button')];
  await wait('profiles', () => !el('profile-settings').hidden && names() === 'alpha,beta');
  if (el('profile').value !== 'alpha' || !el('profile-summary').textContent.includes('model-alpha')) throw Error('default profile');
  await wait('alpha chats', () => known.has('chat') && !el('new').hidden);
  el('profile').value = 'beta';
  el('profile').dispatchEvent(new Event('change'));
  await wait('beta chats', () => known.has('beta-chat') && !known.has('chat'));
  el('profile').value = 'alpha';
  el('profile').dispatchEvent(new Event('change'));
  await wait('alpha again', () => known.has('chat'));
  el('new').click();
  await wait('created', () => selected?.id === 'chat');
  const transfer = new DataTransfer();
  transfer.items.add(new File(['fixture attachment'], 'notes.txt', {type:'text/plain'}));
  el('file').files = transfer.files;
  el('file').dispatchEvent(new Event('change'));
  if (!el('pending').textContent.includes('notes.txt')) throw Error('attachment not listed');
  el('prompt').value = 'upload it';
  el('prompt').dispatchEvent(new Event('input'));
  el('send').click();
  await wait('approval', () => el('controls').textContent.includes('terminal') && el('controls').textContent.includes('echo fixture'));
  buttons().find(button => button.textContent === 'Approve once').click();
  await wait('clarification', () => el('controls').textContent.includes('Which colour?'));
  const answer = el('controls').querySelector('textarea');
  answer.value = 'blue';
  answer.dispatchEvent(new Event('input'));
  buttons().find(button => button.textContent === 'Answer').click();
  await wait('terminal', () => el('receipt').textContent.includes('turn-1') && el('messages').textContent.includes('uploaded and approved'));
  if (el('controls').textContent) throw Error('controls left after settlement');
  if (el('messages').textContent.includes('beta')) throw Error('beta chat leaked');
  el('prompt').value = 'second turn';
  el('prompt').dispatchEvent(new Event('input'));
  el('send').click();
  await wait('snapshot approval', () => el('controls').textContent.includes('echo snapshot'));
  buttons().find(button => button.textContent === 'Deny').click();
  await wait('second terminal', () => el('receipt').textContent.includes('turn-2') && el('messages').textContent.includes('denied turn finished'));
  if (el('controls').textContent) throw Error('snapshot approval left after denial');
  el('logout').addEventListener('submit', event => event.preventDefault());
  el('logout').dispatchEvent(new Event('submit', {bubbles:true, cancelable:true}));
  if (el('messages').textContent || el('live').textContent || el('profile-summary').textContent || known.size) throw Error('private content after sign out');
"#;

async fn exercise(prefix: &str) {
    let state = Fixture::default();
    browser::run(prefix, routes(state.clone()), CHECKS).await;
    let store = state.lock().unwrap();
    assert_eq!(store.tickets, 1);
    assert_eq!(store.uploads, 1);
    assert_eq!(store.attached.len(), 1);
    assert_eq!(store.submissions.len(), 2);
    assert_eq!(
        store.submissions[0]["attachments"],
        json!([{"path":"C:/fixture/session/attachments/notes.txt"}])
    );
    assert_eq!(store.submissions[0]["text"], "upload it");
    assert!(
        store
            .submissions[0]["submission_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty())
    );
    assert_eq!(store.submissions[1]["text"], "second turn");
    assert!(store.submissions[1].get("attachments").is_none());
    assert_eq!(
        store.approvals,
        vec![
            json!({"choice":"once","execution_generation":7}),
            json!({"choice":"deny","execution_generation":8})
        ]
    );
    assert_eq!(
        store.clarifications,
        vec![json!({"answer":"blue","execution_generation":7})]
    );
    assert!(store.profile_queries.iter().any(|profile| profile == "beta"));
    assert!(store.profile_queries.iter().any(|profile| profile == "alpha"));
}

#[tokio::test]
#[ignore = "set MERCURY_TEST_CHROME to a Chromium executable"]
async fn browser_workspace_chooses_a_profile_uploads_attaches_approves_and_signs_out() {
    exercise("").await;
    exercise("/mercury").await;
}

async fn member_routes() -> Router {
    Router::new()
        .route(
            "/api/profiles",
            get(|| async { StatusCode::FORBIDDEN }),
        )
        .route(
            "/api/auth/me",
            get(|| async { Json(json!({"user_id":"reader","member_id":"member"})) }),
        )
        .route(
            "/api/sessions",
            get(|| async {
                Json(json!({"sessions":[{"id":"allowed","title":"Allowed"}],"total":1}))
            }),
        )
        .route(
            "/api/sessions/allowed/messages",
            get(|| async {
                Json(json!({"session_id":"allowed",
                    "messages":[{"role":"assistant","content":"allowed message"}],
                    "pagination":{"has_more":false}}))
            }),
        )
}

#[tokio::test]
#[ignore = "set MERCURY_TEST_CHROME to a Chromium executable"]
async fn browser_member_sees_only_granted_chats_and_no_composers_or_approvals() {
    browser::run(
        "",
        member_routes().await,
        r#"
      await wait('member chats', () => known.has('allowed'));
      if (!el('compose').hidden || !el('new').hidden || !el('profile-settings').hidden) throw Error('member controls');
      if (el('controls').textContent || el('pending').textContent) throw Error('member controls content');
      known.get('allowed').click();
      await wait('loaded', () => !selected.loading);
      if (!el('messages').textContent.includes('allowed message')) throw Error('allowed history');
      if (el('messages').textContent.includes('beta')) throw Error('private history');
    "#,
    )
    .await;
}

struct Uploaded {
    profile: String,
    filename: String,
    body: String,
}

struct Submitted {
    profile: String,
    body: Value,
}

#[derive(Default)]
struct RegressionStore {
    profile_queries: Vec<String>,
    uploads: Vec<Uploaded>,
    attachments: Vec<Value>,
    submissions: Vec<Submitted>,
    tickets: usize,
    fail_submissions: Vec<usize>,
    upload_delay_ms: u64,
    profiles_delay_ms: u64,
    identity_delay_ms: u64,
    member: bool,
    profiles_unavailable: bool,
    profiles_unavailable_responses: usize,
    active_runs: bool,
    drop_streams: bool,
    history_queries: Vec<String>,
    event_connections: usize,
    event_queries: Vec<String>,
    event_cursors: Vec<String>,
    completion_order: Vec<&'static str>,
}

type Regression = Arc<Mutex<RegressionStore>>;

fn query_param(uri: &OriginalUri, name: &str) -> String {
    uri.0.query()
        .unwrap_or_default()
        .split('&')
        .find_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            (key == name).then(|| value.to_owned())
        })
        .unwrap_or_default()
}

fn upload_filename(body: &str) -> String {
    body.split("filename=\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .unwrap_or("")
        .to_owned()
}

async fn regression_profiles(State(state): State<Regression>) -> Response {
    let (delay, unavailable) = {
        let mut store = state.lock().unwrap();
        let unavailable = store.profiles_unavailable;
        let one_shot = store.profiles_unavailable_responses > 0;
        if one_shot {
            store.profiles_unavailable_responses -= 1;
        }
        (store.profiles_delay_ms, unavailable || one_shot)
    };
    if delay > 0 {
        tokio::time::sleep(Duration::from_millis(delay)).await;
    }
    state.lock().unwrap().completion_order.push("profiles");
    if unavailable {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    Json(json!({"profiles":[
        {"name":"alpha","is_default":true,"model":"model-alpha","provider":"provider-alpha","display_name":"Alpha"},
        {"name":"beta","is_default":false,"model":"model-beta","provider":"provider-beta","display_name":"Beta"}
    ]})).into_response()
}

async fn regression_identity(State(state): State<Regression>) -> Json<Value> {
    let (delay, member) = {
        let store = state.lock().unwrap();
        (store.identity_delay_ms, store.member)
    };
    if delay > 0 {
        tokio::time::sleep(Duration::from_millis(delay)).await;
    }
    state.lock().unwrap().completion_order.push("identity");
    if member {
        Json(json!({"user_id":"reader","member_id":"member"}))
    } else {
        Json(json!({"user_id":"owner"}))
    }
}

async fn regression_ticket(State(state): State<Regression>) -> Json<Value> {
    let mut store = state.lock().unwrap();
    store.tickets += 1;
    Json(json!({"ticket":format!("fixture-{}", store.tickets)}))
}

async fn regression_upload(
    State(state): State<Regression>,
    uri: OriginalUri,
    headers: HeaderMap,
    body: String,
) -> Json<Value> {
    let profile = query_param(&uri, "profile");
    let filename = upload_filename(&body);
    assert!(
        headers[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("multipart/form-data")
    );
    let delay = state.lock().unwrap().upload_delay_ms;
    if delay > 0 {
        tokio::time::sleep(Duration::from_millis(delay)).await;
    }
    let size = body.len();
    let mut store = state.lock().unwrap();
    let path = format!(
        "C:/fixture/uploads/{}-{profile}-{filename}",
        store.uploads.len() + 1
    );
    store.uploads.push(Uploaded {
        profile,
        filename,
        body,
    });
    Json(json!({"ok":true,"size":size,"path":path,
        "staged_upload":{"install_id":"fixture-install","profile_home":"C:/fixture/home","path":path}}))
}

async fn regression_ws_upgrade(
    ws: axum::extract::ws::WebSocketUpgrade,
    State(state): State<Regression>,
) -> Response {
    ws.protocols(["hermes-gateway-v1"])
        .on_upgrade(move |socket| regression_ws_session(socket, state))
}

async fn regression_ws_session(mut socket: axum::extract::ws::WebSocket, state: Regression) {
    use axum::extract::ws::Message;
    let ready = json!({"jsonrpc":"2.0","method":"event","params":{"type":"gateway.ready"}});
    socket.send(Message::Text(ready.to_string().into())).await.unwrap();
    let Some(Ok(Message::Text(data))) = socket.recv().await else { return };
    let resume: Value = serde_json::from_str(&data).unwrap();
    assert_eq!(resume["method"], "session.resume");
    let session_id = resume["params"]["session_id"].as_str().unwrap().to_owned();
    socket
        .send(Message::Text(
            json!({"jsonrpc":"2.0","id":resume["id"],"result":{"session_id":session_id}})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let Some(Ok(Message::Text(data))) = socket.recv().await else { return };
    let attach: Value = serde_json::from_str(&data).unwrap();
    assert_eq!(attach["method"], "file.attach");
    assert_eq!(attach["params"]["session_id"], session_id);
    let name = attach["params"]["name"].as_str().unwrap().to_owned();
    let index = {
        let mut store = state.lock().unwrap();
        store.attachments.push(attach["params"].clone());
        store.attachments.len()
    };
    let path = format!("C:/fixture/session/attachments/{index}/{name}");
    socket
        .send(Message::Text(
            json!({"jsonrpc":"2.0","id":attach["id"],"result":{
                "attached":true,"uploaded":true,"name":name,
                "path":path,"ref_text":format!("@file:{path}")}})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    while let Some(Ok(_)) = socket.recv().await {}
}

async fn regression_sessions(State(state): State<Regression>, uri: OriginalUri) -> Json<Value> {
    let profile = query_param(&uri, "profile");
    state.lock().unwrap().profile_queries.push(profile);
    Json(json!({"sessions":[{"id":"shared-chat","title":"Shared chat"}],"total":1}))
}

async fn regression_history(
    State(state): State<Regression>,
    Path(id): Path<String>,
    uri: OriginalUri,
) -> Json<Value> {
    state.lock().unwrap().history_queries.push(query_param(&uri, "profile"));
    Json(json!({"session_id":id,"messages":[],"pagination":{"has_more":false}}))
}

async fn regression_submit(
    State(state): State<Regression>,
    uri: OriginalUri,
    Json(body): Json<Value>,
) -> Response {
    let profile = query_param(&uri, "profile");
    let (count, fail, active) = {
        let mut store = state.lock().unwrap();
        store.submissions.push(Submitted {
            profile,
            body: body.clone(),
        });
        let count = store.submissions.len();
        let fail = store.fail_submissions.contains(&count);
        let active = store.active_runs;
        (count, fail, active)
    };
    if fail {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    if active {
        return (
            StatusCode::ACCEPTED,
            Json(json!({
                "ref":{"session_id":"shared-chat"},
                "admission_id":format!("started-{count}"),
                "status":"started"
            })),
        )
            .into_response();
    }
    (
        StatusCode::ACCEPTED,
        Json(json!({
            "ref":{"session_id":"shared-chat"},
            "admission_id":format!("accepted-{count}"),
            "status":"terminal",
            "outcome":"complete",
            "result":{"text":"accepted"}
        })),
    )
        .into_response()
}

async fn regression_run(
    State(state): State<Regression>,
    Path((id, admission)): Path<(String, String)>,
) -> Json<Value> {
    if state.lock().unwrap().active_runs {
        return Json(json!({"receipt":{"status":"started","ref":{"session_id":id},
            "admission_id":admission}}));
    }
    Json(json!({"receipt":{"status":"terminal","outcome":"complete","ref":{"session_id":id},
        "admission_id":admission,"result":{"text":"accepted"}}}))
}

async fn regression_events(
    State(state): State<Regression>,
    Path((_id, _admission)): Path<(String, String)>,
    uri: OriginalUri,
) -> Response {
    let profile = query_param(&uri, "profile");
    let cursor = query_param(&uri, "cursor");
    let drop_streams = {
        let mut store = state.lock().unwrap();
        store.event_connections += 1;
        store.event_queries.push(profile);
        store.event_cursors.push(cursor.clone());
        store.drop_streams
    };
    let first = r#"id: delta-1
event: message.delta
data: {"delta":"first"}

"#;
    let second = r#"id: delta-2
event: message.delta
data: {"delta":" second"}

"#;
    let finished = r#"id: done
event: run.completed
data: {"type":"run.completed","status":"completed","receipt":{"status":"terminal","outcome":"complete","ref":{"session_id":"shared-chat"},"admission_id":"started-1","result":{"text":"watched"}}}

"#;
    if cursor == "delta-1" {
        return (
            [(header::CONTENT_TYPE, "text/event-stream")],
            format!("{second}{finished}"),
        )
            .into_response();
    }
    if drop_streams {
        return ([(header::CONTENT_TYPE, "text/event-stream")], first).into_response();
    }
    let head = stream::once(async move { Ok::<_, Infallible>(Bytes::copy_from_slice(first.as_bytes())) });
    let wait = state.clone();
    let next = stream::once(async move {
        for _ in 0..1000 {
            if wait
                .lock()
                .unwrap()
                .history_queries
                .iter()
                .any(|profile| profile == "alpha")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok::<_, Infallible>(Bytes::copy_from_slice(second.as_bytes()))
    });
    let done = stream::once(async move {
        tokio::time::sleep(Duration::from_millis(400)).await;
        Ok::<_, Infallible>(Bytes::copy_from_slice(finished.as_bytes()))
    });
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        Body::from_stream(head.chain(next).chain(done)),
    )
        .into_response()
}

fn regression_routes(state: Regression) -> Router {
    Router::new()
        .route("/api/profiles", get(regression_profiles))
        .route("/api/auth/me", get(regression_identity))
        .route("/api/auth/ws-ticket", post(regression_ticket))
        .route("/api/chat/file-upload", post(regression_upload))
        .route("/api/ws", get(regression_ws_upgrade))
        .route("/api/sessions", get(regression_sessions))
        .route("/api/sessions/{id}/messages", get(regression_history))
        .route("/api/sessions/{id}/runs", post(regression_submit))
        .route("/api/sessions/{id}/runs/{admission}", get(regression_run))
        .route("/api/sessions/{id}/runs/{admission}/events", get(regression_events))
        .with_state(state)
}

#[tokio::test]
#[ignore = "set MERCURY_TEST_CHROME to a Chromium executable"]
async fn browser_workspace_keeps_same_id_drafts_and_staged_files_separate_per_profile() {
    let state = Regression::default();
    state.lock().unwrap().fail_submissions.push(1);
    browser::run(
        "",
        regression_routes(state.clone()),
        r#"
      const type = value => { el('prompt').value = value; el('prompt').dispatchEvent(new Event('input')); };
      const choose = (name, content) => {
        const transfer = new DataTransfer();
        transfer.items.add(new File([content], name, {type:'text/plain'}));
        el('file').files = transfer.files;
        el('file').dispatchEvent(new Event('change'));
      };
      await wait('profiles', () => !el('profile-settings').hidden && activeProfile === 'alpha' && known.has('shared-chat'));
      known.get('shared-chat').click();
      await wait('alpha loaded', () => selected?.state && !selected.loading);
      type('alpha draft');
      choose('alpha.txt', 'alpha file');
      if (!el('pending').textContent.includes('alpha.txt')) throw Error('alpha attachment not listed');
      el('send').click();
      await wait('alpha unconfirmed', () => selected.state.notice.includes('unconfirmed') && !selected.state.sending);
      if (!el('pending').textContent.includes('ready')) throw Error('alpha stage not ready');
      el('profile').value = 'beta';
      el('profile').dispatchEvent(new Event('change'));
      await wait('beta list', () => activeProfile === 'beta' && known.has('shared-chat'));
      known.get('shared-chat').click();
      await wait('beta loaded', () => selected?.state && !selected.loading);
      if (el('prompt').value !== '' || el('pending').textContent) throw Error('alpha draft leaked into beta');
      type('beta draft');
      choose('beta.txt', 'beta file');
      el('send').click();
      await wait('beta accepted', () => el('receipt').textContent.includes('accepted-2') && !selected.state.sending);
      el('profile').value = 'alpha';
      el('profile').dispatchEvent(new Event('change'));
      await wait('alpha list again', () => activeProfile === 'alpha' && known.has('shared-chat'));
      known.get('shared-chat').click();
      await wait('alpha draft restored', () => selected?.state && !selected.loading);
      if (el('prompt').value !== 'alpha draft' ||
          !el('pending').textContent.includes('alpha.txt') ||
          !el('pending').textContent.includes('ready')) throw Error('alpha draft lost');
      el('send').click();
      await wait('alpha accepted', () => el('receipt').textContent.includes('accepted-3') && !selected.state.sending);
    "#,
    )
    .await;
    let store = state.lock().unwrap();
    assert_eq!(store.uploads.len(), 2);
    assert_eq!(store.uploads[0].profile, "alpha");
    assert_eq!(store.uploads[1].profile, "beta");
    assert!(store.profile_queries.iter().any(|profile| profile == "alpha"));
    assert!(store.profile_queries.iter().any(|profile| profile == "beta"));
    assert_eq!(store.attachments.len(), 2);
    assert_eq!(store.submissions.len(), 3);
    assert_eq!(store.submissions[0].profile, "alpha");
    assert_eq!(store.submissions[1].profile, "beta");
    assert_eq!(store.submissions[2].profile, "alpha");
    assert_eq!(store.submissions[0].body["text"], "alpha draft");
    assert_eq!(store.submissions[1].body["text"], "beta draft");
    assert_eq!(store.submissions[2].body["text"], "alpha draft");
    assert_ne!(
        store.submissions[0].body["attachments"][0]["path"],
        store.submissions[1].body["attachments"][0]["path"]
    );
    assert_eq!(
        store.submissions[2].body["attachments"][0]["path"],
        store.submissions[0].body["attachments"][0]["path"]
    );
    assert_eq!(
        store.submissions[2].body["submission_id"],
        store.submissions[0].body["submission_id"]
    );
}

#[tokio::test]
#[ignore = "set MERCURY_TEST_CHROME to a Chromium executable"]
async fn browser_workspace_profile_switch_during_upload_discards_stale_submission() {
    let state = Regression::default();
    state.lock().unwrap().upload_delay_ms = 600;
    browser::run(
        "",
        regression_routes(state.clone()),
        r#"
      const type = value => { el('prompt').value = value; el('prompt').dispatchEvent(new Event('input')); };
      await wait('profiles', () => !el('profile-settings').hidden && activeProfile === 'alpha' && known.has('shared-chat'));
      known.get('shared-chat').click();
      await wait('alpha loaded', () => selected?.state && !selected.loading);
      type('alpha slow');
      const transfer = new DataTransfer();
      transfer.items.add(new File(['slow-upload'], 'slow.txt', {type:'text/plain'}));
      el('file').files = transfer.files;
      el('file').dispatchEvent(new Event('change'));
      el('send').click();
      await new Promise(resolve => setTimeout(resolve, 100));
      if (!selected.state.sending) throw Error('upload did not start');
      el('profile').value = 'beta';
      el('profile').dispatchEvent(new Event('change'));
      await wait('beta list', () => activeProfile === 'beta' && known.has('shared-chat'));
      known.get('shared-chat').click();
      await wait('beta loaded', () => selected?.state && !selected.loading);
      type('beta draft during upload');
      await new Promise(resolve => setTimeout(resolve, 900));
      if (el('prompt').value !== 'beta draft during upload' || el('pending').textContent) throw Error('stale upload touched beta');
      if (el('notice').textContent.includes('Sending')) throw Error('stale send notice');
      el('profile').value = 'alpha';
      el('profile').dispatchEvent(new Event('change'));
      await wait('alpha again', () => activeProfile === 'alpha' && known.has('shared-chat'));
      known.get('shared-chat').click();
      await wait('alpha draft back', () => selected?.state && !selected.loading);
      if (el('prompt').value !== 'alpha slow' || !el('pending').textContent.includes('slow.txt')) throw Error('alpha draft lost');
      if (selected.state.sending) throw Error('stale send still marked as sending');
      if (el('receipt').textContent) throw Error('stale send notice left behind');
      el('send').click();
      await wait('alpha accepted', () => el('receipt').textContent.includes('accepted-1') && !selected.state.sending);
    "#,
    )
    .await;
    let store = state.lock().unwrap();
    assert_eq!(store.uploads.len(), 2);
    assert!(store.uploads.iter().all(|upload| upload.profile == "alpha"));
    assert_eq!(store.tickets, 1);
    assert_eq!(store.attachments.len(), 1);
    assert_eq!(store.submissions.len(), 1);
    assert_eq!(store.submissions[0].profile, "alpha");
    assert_eq!(store.submissions[0].body["text"], "alpha slow");
    assert_eq!(
        store.submissions[0].body["attachments"],
        json!([{"path":"C:/fixture/session/attachments/1/slow.txt"}])
    );
}

#[tokio::test]
#[ignore = "set MERCURY_TEST_CHROME to a Chromium executable"]
async fn browser_workspace_retry_identity_tracks_staged_attachment_identity() {
    let state = Regression::default();
    state.lock().unwrap().fail_submissions.extend([1, 2]);
    browser::run(
        "",
        regression_routes(state.clone()),
        r#"
      const type = value => { el('prompt').value = value; el('prompt').dispatchEvent(new Event('input')); };
      const choose = content => {
        const transfer = new DataTransfer();
        transfer.items.add(new File([content], 'notes.txt', {type:'text/plain'}));
        el('file').files = transfer.files;
        el('file').dispatchEvent(new Event('change'));
      };
      await wait('profiles', () => !el('profile-settings').hidden && activeProfile === 'alpha' && known.has('shared-chat'));
      known.get('shared-chat').click();
      await wait('loaded', () => selected?.state && !selected.loading);
      type('replace draft');
      choose('first content');
      if (!el('pending').textContent.includes('notes.txt')) throw Error('attachment not listed');
      el('send').click();
      await wait('first unconfirmed', () => selected.state.notice.includes('unconfirmed') && !selected.state.sending);
      if (el('send').textContent !== 'Retry') throw Error('retry not offered');
      el('send').click();
      await wait('second unconfirmed', () => !selected.state.sending && selected.state.notice.includes('unconfirmed'));
      if (el('send').textContent !== 'Retry') throw Error('retry not kept');
      const remove = [...el('pending').querySelectorAll('button')].find(button => button.textContent === 'Remove');
      if (!remove) throw Error('no remove button');
      remove.click();
      if (el('pending').textContent) throw Error('attachment not removed');
      choose('replacement content');
      el('send').click();
      await wait('replacement accepted', () => el('receipt').textContent.includes('accepted-3') && !selected.state.sending);
    "#,
    )
    .await;
    let store = state.lock().unwrap();
    assert_eq!(store.uploads.len(), 2);
    assert_eq!(store.uploads[0].filename, "notes.txt");
    assert_eq!(store.uploads[1].filename, "notes.txt");
    assert!(store.uploads[0].body.contains("first content"));
    assert!(store.uploads[1].body.contains("replacement content"));
    assert_eq!(store.attachments.len(), 2);
    assert_eq!(store.tickets, 2);
    assert_eq!(store.submissions.len(), 3);
    let first = &store.submissions[0].body;
    let second = &store.submissions[1].body;
    let replacement = &store.submissions[2].body;
    assert_eq!(first["text"], "replace draft");
    assert_eq!(second["submission_id"], first["submission_id"]);
    assert_eq!(second["attachments"], first["attachments"]);
    assert_eq!(replacement["text"], "replace draft");
    assert_ne!(
        replacement["submission_id"],
        first["submission_id"]
    );
    assert_ne!(
        replacement["attachments"][0]["path"],
        first["attachments"][0]["path"]
    );
}

async fn exercise_picker_order(member: bool, profiles_first: bool) {
    let state = Regression::default();
    {
        let mut store = state.lock().unwrap();
        store.member = member;
        if profiles_first {
            store.identity_delay_ms = 300;
        } else {
            store.profiles_delay_ms = 300;
        }
    }
    let checks = match (member, profiles_first) {
        (true, true) => r#"
      await wait('profiles first', () => profilesReady && profiles.length === 2);
      if (!el('profile-settings').hidden) throw Error('member picker visible before identity');
      await new Promise(resolve => setTimeout(resolve, 450));
      if (canSend || !el('profile-settings').hidden || !el('compose').hidden || !el('new').hidden) throw Error('member picker visible');
      await wait('member list', () => known.has('shared-chat'));
        "#,
        (true, false) => r#"
      await new Promise(resolve => setTimeout(resolve, 100));
      if (!el('profile-settings').hidden) throw Error('member picker visible before profiles');
      await wait('profiles later', () => profilesReady && profiles.length === 2);
      if (canSend || !el('profile-settings').hidden || !el('compose').hidden || !el('new').hidden) throw Error('member picker visible');
      await wait('member list', () => known.has('shared-chat'));
        "#,
        (false, true) => r#"
      await wait('profiles first', () => profiles.length === 2);
      if (!el('profile-settings').hidden) throw Error('picker visible before identity');
      await wait('identity later', () => !el('new').hidden);
      if (el('profile-settings').hidden || activeProfile !== 'alpha') throw Error('owner picker missing');
        "#,
        (false, false) => r#"
      await wait('identity first', () => canSend);
      if (!el('new').hidden) throw Error('new chat visible before profiles');
      if (!el('profile-settings').hidden) throw Error('picker visible before profiles');
      await wait('profiles later', () => profilesReady && profiles.length === 2);
      if (el('new').hidden || el('profile-settings').hidden || activeProfile !== 'alpha') throw Error('owner picker missing');
        "#,
    };
    browser::run("", regression_routes(state.clone()), checks).await;
    let store = state.lock().unwrap();
    let expected = if profiles_first {
        vec!["profiles", "identity"]
    } else {
        vec!["identity", "profiles"]
    };
    assert_eq!(store.completion_order, expected);
}

#[tokio::test]
#[ignore = "set MERCURY_TEST_CHROME to a Chromium executable"]
async fn browser_workspace_member_with_view_profile_hides_picker_when_profiles_respond_first() {
    exercise_picker_order(true, true).await;
}

#[tokio::test]
#[ignore = "set MERCURY_TEST_CHROME to a Chromium executable"]
async fn browser_workspace_member_with_view_profile_hides_picker_when_identity_responds_first() {
    exercise_picker_order(true, false).await;
}

#[tokio::test]
#[ignore = "set MERCURY_TEST_CHROME to a Chromium executable"]
async fn browser_workspace_profile_picker_waits_for_identity_when_profiles_respond_first() {
    exercise_picker_order(false, true).await;
}

#[tokio::test]
#[ignore = "set MERCURY_TEST_CHROME to a Chromium executable"]
async fn browser_workspace_profile_picker_waits_for_profiles_when_identity_responds_first() {
    exercise_picker_order(false, false).await;
}

#[tokio::test]
#[ignore = "set MERCURY_TEST_CHROME to a Chromium executable"]
async fn browser_workspace_waits_for_slow_initial_profile_choice_before_chat_interaction() {
    let state = Regression::default();
    state.lock().unwrap().profiles_delay_ms = 500;
    browser::run(
        "",
        regression_routes(state.clone()),
        r#"
      await wait('identity ready', () => canSend);
      if (profilesReady) throw Error('profiles settled too early');
      if (!el('new').hidden) throw Error('new chat enabled before profiles');
      if (!el('compose').hidden) throw Error('composer enabled before profiles');
      if (known.size) throw Error('chat list loaded before profiles');
      await wait('profiles ready', () => profilesReady && activeProfile === 'alpha' && known.has('shared-chat'));
      if (el('new').hidden) throw Error('new chat missing after profiles');
      known.get('shared-chat').click();
      await wait('loaded', () => selected?.state && !selected.loading);
      el('prompt').value = 'delayed draft';
      el('prompt').dispatchEvent(new Event('input'));
      el('send').click();
      await wait('accepted', () => el('receipt').textContent.includes('accepted-1'));
    "#,
    )
    .await;
    let store = state.lock().unwrap();
    assert_eq!(store.submissions.len(), 1);
    assert_eq!(store.submissions[0].profile, "alpha");
    assert_eq!(store.submissions[0].body["text"], "delayed draft");
    assert!(store.profile_queries.iter().all(|profile| profile == "alpha"));
}

#[tokio::test]
#[ignore = "set MERCURY_TEST_CHROME to a Chromium executable"]
async fn browser_workspace_refresh_with_slow_profiles_keeps_draft_and_waits_before_interaction() {
    let state = Regression::default();
    state.lock().unwrap().profiles_delay_ms = 400;
    browser::run(
        "",
        regression_routes(state.clone()),
        r#"
      const type = value => { el('prompt').value = value; el('prompt').dispatchEvent(new Event('input')); };
      await wait('ready', () => profilesReady && activeProfile === 'alpha' && known.has('shared-chat'));
      known.get('shared-chat').click();
      await wait('loaded', () => selected?.state && !selected.loading);
      type('draft across refresh');
      el('refresh').click();
      if (profilesReady || !el('new').hidden || !el('compose').hidden) throw Error('refresh enabled chat before profiles');
      if (known.has('shared-chat')) throw Error('refresh kept stale chat list');
      await wait('refresh ready', () => profilesReady && activeProfile === 'alpha' && known.has('shared-chat'));
      known.get('shared-chat').click();
      await wait('reloaded', () => selected?.state && !selected.loading);
      if (el('prompt').value !== 'draft across refresh') throw Error('draft lost on refresh');
      el('send').click();
      await wait('accepted', () => el('receipt').textContent.includes('accepted-1'));
    "#,
    )
    .await;
    let store = state.lock().unwrap();
    assert_eq!(store.submissions.len(), 1);
    assert_eq!(store.submissions[0].profile, "alpha");
    assert_eq!(store.submissions[0].body["text"], "draft across refresh");
}

#[tokio::test]
#[ignore = "set MERCURY_TEST_CHROME to a Chromium executable"]
async fn browser_workspace_page_restore_with_slow_profiles_waits_and_keeps_the_open_draft() {
    let state = Regression::default();
    state.lock().unwrap().profiles_delay_ms = 400;
    browser::run(
        "",
        regression_routes(state.clone()),
        r#"
      const type = value => { el('prompt').value = value; el('prompt').dispatchEvent(new Event('input')); };
      await wait('ready', () => profilesReady && activeProfile === 'alpha' && known.has('shared-chat'));
      known.get('shared-chat').click();
      await wait('loaded', () => selected?.state && !selected.loading);
      type('draft across restore');
      window.dispatchEvent(new PageTransitionEvent('pageshow', {persisted:true}));
      if (profilesReady || !el('new').hidden || !el('compose').hidden) throw Error('page restore enabled chat before profiles');
      await wait('restored', () => profilesReady && activeProfile === 'alpha');
      if (el('compose').hidden) throw Error('composer missing after restore');
      if (el('prompt').value !== 'draft across restore') throw Error('draft lost on page restore');
      el('send').click();
      await wait('accepted', () => el('receipt').textContent.includes('accepted-1'));
    "#,
    )
    .await;
    let store = state.lock().unwrap();
    assert_eq!(store.submissions.len(), 1);
    assert_eq!(store.submissions[0].profile, "alpha");
    assert_eq!(store.submissions[0].body["text"], "draft across restore");
}

#[tokio::test]
#[ignore = "set MERCURY_TEST_CHROME to a Chromium executable"]
async fn browser_workspace_profile_listing_unavailable_keeps_default_chat_fallback() {
    let state = Regression::default();
    state.lock().unwrap().profiles_unavailable = true;
    browser::run(
        "",
        regression_routes(state.clone()),
        r#"
      const type = value => { el('prompt').value = value; el('prompt').dispatchEvent(new Event('input')); };
      await wait('fallback list', () => profilesReady && known.has('shared-chat'));
      if (profiles.length || activeProfile !== '' || !el('profile-settings').hidden) throw Error('profile state not in fallback');
      if (el('new').hidden) throw Error('new chat disabled in fallback');
      known.get('shared-chat').click();
      await wait('loaded', () => selected?.state && !selected.loading);
      type('fallback draft');
      el('send').click();
      await wait('accepted', () => el('receipt').textContent.includes('accepted-1'));
      if (el('prompt').value !== '') throw Error('draft not cleared after send');
    "#,
    )
    .await;
    let store = state.lock().unwrap();
    assert_eq!(store.submissions.len(), 1);
    assert_eq!(store.submissions[0].profile, "");
    assert_eq!(store.submissions[0].body["text"], "fallback draft");
    assert!(store.profile_queries.iter().all(|profile| profile.is_empty()));
}

#[tokio::test]
#[ignore = "set MERCURY_TEST_CHROME to a Chromium executable"]
async fn browser_workspace_recovers_fallback_draft_and_retry_id_after_profile_503() {
    let state = Regression::default();
    {
        let mut store = state.lock().unwrap();
        store.profiles_unavailable_responses = 1;
        store.fail_submissions.push(1);
    }
    browser::run(
        "",
        regression_routes(state.clone()),
        r#"
      const type = value => { el('prompt').value = value; el('prompt').dispatchEvent(new Event('input')); };
      await wait('fallback list', () => profilesReady && activeProfile === '' && known.has('shared-chat'));
      known.get('shared-chat').click();
      await wait('fallback loaded', () => selected?.state && !selected.loading);
      if (selected.state.profile !== '') throw Error('fallback draft not bound to provisional profile');
      type('fallback retry');
      el('send').click();
      await wait('unconfirmed', () => selected.state.notice.includes('unconfirmed') && !selected.state.sending);
      if (el('send').textContent !== 'Retry' || !selected.state.retry?.submission_id) throw Error('retry not kept in fallback');
      el('refresh').click();
      await wait('profiles recovered', () => profilesReady && profiles.length === 2 && activeProfile === 'alpha' && known.has('shared-chat'));
      el('profile').value = 'beta';
      el('profile').dispatchEvent(new Event('change'));
      await wait('beta list', () => activeProfile === 'beta' && known.has('shared-chat'));
      known.get('shared-chat').click();
      await wait('beta loaded', () => selected?.state && !selected.loading);
      if (el('prompt').value !== '' || el('send').textContent !== 'Send') throw Error('fallback draft leaked to beta');
      el('profile').value = 'alpha';
      el('profile').dispatchEvent(new Event('change'));
      await wait('alpha list', () => activeProfile === 'alpha' && known.has('shared-chat'));
      known.get('shared-chat').click();
      await wait('alpha loaded', () => selected?.state && !selected.loading);
      if (selected.state.profile !== 'alpha') throw Error('fallback draft did not adopt the confirmed default profile');
      if (el('prompt').value !== 'fallback retry') throw Error('stored draft text lost after profile recovery');
      if (el('send').textContent !== 'Retry' || !selected.state.retry?.submission_id) throw Error('retry identity lost after profile recovery');
      el('send').click();
      await wait('accepted', () => el('receipt').textContent.includes('accepted-2') && !selected.state.sending);
    "#,
    )
    .await;
    let store = state.lock().unwrap();
    assert_eq!(store.profile_queries[0], "");
    assert_eq!(store.submissions.len(), 2);
    assert_eq!(store.submissions[0].profile, "");
    assert_eq!(store.submissions[1].profile, "alpha");
    assert_eq!(store.submissions[0].body["text"], "fallback retry");
    assert_eq!(store.submissions[1].body["text"], "fallback retry");
    let first_id = store.submissions[0].body["submission_id"].as_str().unwrap();
    let second_id = store.submissions[1].body["submission_id"].as_str().unwrap();
    assert!(!first_id.is_empty());
    assert_eq!(first_id, second_id);
}

#[tokio::test]
#[ignore = "set MERCURY_TEST_CHROME to a Chromium executable"]
async fn browser_workspace_applies_events_after_fallback_profile_recovery() {
    let state = Regression::default();
    {
        let mut store = state.lock().unwrap();
        store.profiles_unavailable_responses = 1;
        store.active_runs = true;
    }
    browser::run(
        "",
        regression_routes(state.clone()),
        r#"
      const type = value => { el('prompt').value = value; el('prompt').dispatchEvent(new Event('input')); };
      await wait('fallback list', () => profilesReady && activeProfile === '' && known.has('shared-chat'));
      known.get('shared-chat').click();
      await wait('fallback loaded', () => selected?.state && !selected.loading);
      if (selected.state.profile !== '') throw Error('fallback turn not under provisional profile');
      type('active draft');
      el('send').click();
      await wait('first delta', () => el('live').textContent.includes('first'));
      if (selected.state.run?.profile !== '') throw Error('fallback run profile changed too early');
      el('refresh').click();
      await wait('profiles recovered', () => profilesReady && profiles.length === 2 && activeProfile === 'alpha' && known.has('shared-chat'));
      el('profile').value = 'beta';
      el('profile').dispatchEvent(new Event('change'));
      await wait('beta list', () => activeProfile === 'beta' && known.has('shared-chat'));
      known.get('shared-chat').click();
      await wait('beta loaded', () => selected?.state && !selected.loading);
      if (el('prompt').value !== '' || el('live').textContent !== '' || el('receipt').textContent !== '') throw Error('active run leaked to beta');
      el('profile').value = 'alpha';
      el('profile').dispatchEvent(new Event('change'));
      await wait('alpha list', () => activeProfile === 'alpha' && known.has('shared-chat'));
      known.get('shared-chat').click();
      await wait('alpha loaded', () => selected?.state && !selected.loading);
      if (selected.state.profile !== 'alpha') throw Error('active run profile not adopted');
      await wait('second delta', () => el('live').textContent.includes('first second'));
      await wait('terminal applied', () => el('receipt').textContent.includes('started-1') && selected.state.run === null);
    "#,
    )
    .await;
    let store = state.lock().unwrap();
    assert_eq!(store.submissions.len(), 1);
    assert_eq!(store.submissions[0].profile, "");
    assert_eq!(store.submissions[0].body["text"], "active draft");
    assert_eq!(store.event_connections, 1);
    assert!(store.event_queries.iter().all(|profile| profile.is_empty()));
    assert!(store.history_queries.iter().any(|profile| profile == "beta"));
    assert!(store.history_queries.iter().any(|profile| profile == "alpha"));
}

#[tokio::test]
#[ignore = "set MERCURY_TEST_CHROME to a Chromium executable"]
async fn browser_workspace_reconnects_active_run_after_fallback_profile_recovery() {
    let state = Regression::default();
    {
        let mut store = state.lock().unwrap();
        store.profiles_unavailable_responses = 1;
        store.active_runs = true;
        store.drop_streams = true;
    }
    browser::run(
        "",
        regression_routes(state.clone()),
        r#"
      const type = value => { el('prompt').value = value; el('prompt').dispatchEvent(new Event('input')); };
      await wait('fallback list', () => profilesReady && activeProfile === '' && known.has('shared-chat'));
      known.get('shared-chat').click();
      await wait('fallback loaded', () => selected?.state && !selected.loading);
      type('reconnect draft');
      el('send').click();
      await wait('first delta', () => el('live').textContent.includes('first'));
      el('refresh').click();
      await wait('profiles recovered', () => profilesReady && profiles.length === 2 && activeProfile === 'alpha' && known.has('shared-chat'));
      el('profile').value = 'beta';
      el('profile').dispatchEvent(new Event('change'));
      await wait('beta list', () => activeProfile === 'beta' && known.has('shared-chat'));
      known.get('shared-chat').click();
      await wait('beta loaded', () => selected?.state && !selected.loading);
      if (el('prompt').value !== '' || el('live').textContent !== '' || el('receipt').textContent !== '') throw Error('active run leaked to beta');
      el('profile').value = 'alpha';
      el('profile').dispatchEvent(new Event('change'));
      await wait('alpha list', () => activeProfile === 'alpha' && known.has('shared-chat'));
      known.get('shared-chat').click();
      await wait('alpha loaded', () => selected?.state && !selected.loading);
      if (selected.state.profile !== 'alpha') throw Error('active run profile not adopted');
      await wait('reconnected terminal', () => el('receipt').textContent.includes('started-1') && selected.state.run === null);
    "#,
    )
    .await;
    let store = state.lock().unwrap();
    assert_eq!(store.submissions.len(), 1);
    assert_eq!(store.submissions[0].profile, "");
    assert_eq!(store.submissions[0].body["text"], "reconnect draft");
    assert_eq!(store.event_connections, 2);
    assert_eq!(store.event_queries, vec![String::new(), "alpha".to_owned()]);
    assert_eq!(store.event_cursors, vec![String::new(), "delta-1".to_owned()]);
    assert!(store.history_queries.iter().any(|profile| profile == "beta"));
    assert!(store.history_queries.iter().any(|profile| profile == "alpha"));
}

#[tokio::test]
#[ignore = "set MERCURY_TEST_CHROME to a Chromium executable"]
async fn browser_controls_keep_keyboard_focus_and_drafts_across_reconnect_and_retry() {
    for prefix in ["", "/mercury"] {
        let state = Fixture::default();
        browser::run(prefix, routes(state.clone()), r#"
          await wait('ready', () => known.has('chat') && !el('new').hidden);
          known.get('chat').click();
          await wait('loaded', () => selected?.state && !selected.loading);
          // Inject event boundaries explicitly. Submit, receipt lookup and control POSTs use loopback.
          window.EventSource = class extends EventTarget { close() {} };
          el('prompt').value = 'keyboard controls';
          el('prompt').dispatchEvent(new Event('input'));
          el('send').click();
          await wait('admitted', () => selected.state.run?.stream);
          const run = selected.state.run;
          const emit = (type, data) => run.stream.dispatchEvent(new MessageEvent(type, {data:JSON.stringify(data)}));
          const question = {kind:'clarification',request_id:'ask-1',execution_generation:7,question:'Which colour?'};
          const approval = {kind:'approval',prompt_id:'prompt-1',execution_generation:7,tool_name:'terminal',command:'echo fixture'};
          const panel = el('controls');
          const active = (element, message) => { if (document.activeElement !== element) throw Error(message); };
          el('prompt').focus();
          emit('clarify.request', {payload:question});
          active(el('prompt'), 'incoming controls stole focus');
          const input = panel.querySelector('textarea');
          input.focus();
          input.value = '深蓝色';
          input.dispatchEvent(new Event('input'));
          input.setSelectionRange(1,2);
          input.dispatchEvent(new CompositionEvent('compositionstart', {data:'蓝'}));
          const stream = run.stream;
          stream.onerror();
          await wait('same run reconnected', () => run.stream && run.stream !== stream);
          if (!el('receipt').textContent.includes('Waiting for your answer')) throw Error('idle resume lost waiting status');
          const messages = Array.from({length:512}, (_, i) => ({role:'assistant', text:'turn ' + i}));
          emit('run.snapshot', {pending_controls:[question], messages});
          emit('run.snapshot', {pending_controls:[approval, question]});
          if (panel.firstElementChild.dataset.promptKind !== 'approval' || !panel.lastElementChild.contains(input)) throw Error('replay did not insert before the active answer');
          active(input, 'insertion moved focus');
          emit('run.snapshot', {pending_controls:[question, approval]});
          if (!panel.firstElementChild.contains(input) || panel.lastElementChild.dataset.promptKind !== 'approval') throw Error('replay did not move the approval behind the answer');
          active(input, 'reorder moved focus');
          emit('approval.request', {payload:approval});
          emit('tool.started', {tool_id:'slow',tool:'fixture'});
          if (!el('live').textContent.includes('turn 511') || !el('receipt').textContent.includes('Waiting for your answer')) throw Error('lost waiting status');
          active(input, 'reconnect or sibling replaced the active answer');
          if (input.value !== '深蓝色' || input.selectionStart !== 1 || input.selectionEnd !== 2) throw Error('draft or selection lost');
          input.dispatchEvent(new CompositionEvent('compositionend', {data:'蓝'}));
          if (!input.labels.length || !input.getAttribute('aria-describedby')?.split(' ').some(id => el(id)?.textContent === question.question)) throw Error('answer is not labelled by its question');
          const button = label => [...panel.querySelectorAll('button')].find(node => node.textContent === label);
          // A settled middle card should move to the next heading, never a decision button.
          emit('approval.request', {payload:{...approval,prompt_id:'middle'}});
          emit('approval.request', {payload:{...approval,prompt_id:'last'}});
          const groups = panel.querySelectorAll('[role=group]');
          groups[2].querySelector('button').focus();
          emit('approval.settled', {payload:{prompt_id:'middle'}});
          active(groups[3].querySelector('h3'), 'middle settlement skipped next heading');
          emit('approval.cancelled', {payload:{request_ids:['last']}});
          active(groups[1].querySelector('h3'), 'last settlement skipped previous heading');
          const deny = button('Deny');
          const answer = button('Answer');
          const original = window.fetch;
          let resume, calls = 0;
          const held = new Promise(resolve => { resume = resolve; });
          window.fetch = async (...args) => {
            if (String(args[0]).includes('/approvals/')) {
              ++calls;
              await held;
              return new Response('', {status:503});
            }
            return original(...args);
          };
          deny.focus();
          deny.click();
          button('Approve once').click();
          active(deny, 'pending decision lost focus');
          if (deny.closest('[role=group]')?.getAttribute('aria-busy') !== 'true') throw Error('decision is not busy');
          if (calls !== 1 || deny.getAttribute('aria-disabled') !== 'true') throw Error('decision submitted twice');
          // A replay during submission must leave both the busy guard and draft intact.
          emit('run.snapshot', {pending_controls:[question, approval]});
          button('Deny').click();
          if (calls !== 1) throw Error('snapshot re-enabled the in-flight decision');
          resume();
          await wait('approval failure', () => panel.textContent.includes('Approval was not accepted'));
          active(deny, 'failed decision lost retry focus');
          if (deny.hasAttribute('aria-disabled') || !panel.querySelector('[role=alert]')) throw Error('retry unavailable');
          window.fetch = original;
          deny.click();
          input.focus();
          await wait('denied', () => !button('Deny'));
          active(input, 'decision stole focus back');
          if (input.value !== '深蓝色') throw Error('lost answer after denial');
          input.value = '';
          input.dispatchEvent(new Event('input'));
          answer.focus();
          answer.click();
          active(input, 'empty answer did not return to field');
          if (input.getAttribute('aria-invalid') !== 'true' || !panel.textContent.includes('Enter an answer first')) throw Error('missing answer guidance');
          input.value = '蓝色';
          input.dispatchEvent(new Event('input'));
          if (input.hasAttribute('aria-invalid') || panel.textContent.includes('Enter an answer first')) throw Error('stale validation');
          answer.focus();
          answer.click();
          answer.click();
          active(answer, 'pending answer lost focus');
          if (!input.readOnly) throw Error('answer still editable');
          await wait('answer submitted', () => !panel.childElementCount);
          active(el('prompt'), 'settlement did not restore composer');
        "#).await;
        let store = state.lock().unwrap();
        assert_eq!(
            store.approvals,
            [json!({"choice":"deny","execution_generation":7})]
        );
        assert_eq!(
            store.clarifications,
            [json!({"answer":"蓝色","execution_generation":7})]
        );
    }
}

#[tokio::test]
#[ignore = "set MERCURY_TEST_CHROME to a Chromium executable"]
async fn browser_controls_distinguish_replaced_questions_and_ignore_obsolete_success() {
    let state = Fixture::default();
    browser::run("", routes(state.clone()), r#"
      await wait('ready', () => known.has('chat') && !el('new').hidden);
      known.get('chat').click();
      await wait('loaded', () => selected?.state && !selected.loading);
      window.EventSource = class extends EventTarget { close() {} };
      el('prompt').value = 'new question';
      el('prompt').dispatchEvent(new Event('input'));
      el('send').click();
      await wait('admitted', () => selected.state.run?.stream);
      const run = selected.state.run;
      const panel = el('controls');
      const snapshot = (generation, question) => run.stream.dispatchEvent(new MessageEvent('run.snapshot', {
        data:JSON.stringify({pending_controls:[{kind:'clarification',request_id:'ask-1',execution_generation:generation,question}]})
      }));
      snapshot(7, 'First question');
      const old = panel.querySelector('textarea');
      old.value = 'private draft';
      old.dispatchEvent(new Event('input'));
      const original = window.fetch;
      let resume;
      const held = new Promise(resolve => { resume = resolve; });
      window.fetch = async (...args) => { const response = await original(...args); await held; return response; };
      const submit = panel.querySelector('button');
      submit.focus();
      const previousReply = submit.onclick();
      snapshot(8, 'Second question');
      const current = panel.querySelector('textarea');
      if (current === old || current.value || !panel.textContent.includes('Second question')) throw Error('carried stale question or answer');
      current.focus();
      current.value = 'next draft';
      current.dispatchEvent(new Event('input'));
      resume();
      await previousReply;
      if (document.activeElement !== current || current.value !== 'next draft' || !run.pending.size) throw Error('old response settled the replacement');
      snapshot(8, 'Corrected question');
      if (panel.querySelector('textarea').value || !panel.textContent.includes('Corrected question')) throw Error('changed question reused draft');
      snapshot(9, 'Corrected question');
      if (document.activeElement === document.body) throw Error('lost focus when replacing the focused question');
    "#).await;
    assert_eq!(state.lock().unwrap().clarifications.len(), 1);
}

#[tokio::test]
#[ignore = "set MERCURY_TEST_CHROME to a Chromium executable"]
async fn browser_file_removal_identifies_the_file_and_returns_focus_to_its_neighbor() {
    browser::run("",routes(Fixture::default()), r#"
      await wait('ready', () => known.has('chat') && !el('new').hidden);
      known.get('chat').click();
      await wait('loaded', () => selected?.state && !selected.loading);
      const transfer = new DataTransfer();
      for (const name of ['one.txt','two.txt','three.txt']) transfer.items.add(new File([name], name));
      const picker = el('file');
      picker.focus();
      picker.files = transfer.files;
      picker.dispatchEvent(new Event('change'));
      const buttons = () => [...el('pending').querySelectorAll('button')];
      if (document.activeElement !== picker || !buttons()[1].getAttribute('aria-label')?.includes('two.txt')) throw Error('unnamed file action');
      buttons()[1].focus();
      buttons()[1].click();
      if (document.activeElement !== buttons()[1] || !document.activeElement.getAttribute('aria-label').includes('three.txt')) throw Error('missing next file focus');
      buttons()[1].click();
      if (document.activeElement !== buttons()[0]) throw Error('missing previous file focus');
      buttons()[0].click();
      if (document.activeElement !== picker || buttons().length) throw Error('missing picker focus');
    "#).await;
}
