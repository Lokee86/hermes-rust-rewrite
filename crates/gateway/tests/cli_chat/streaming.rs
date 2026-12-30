//! Streaming fixtures: a burst of immediate chunks and a paced reply.

use super::*;
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::State,
    http::header,
    response::{IntoResponse, Response},
    routing::post,
};
use futures_util::stream;
use serde_json::{Value, json};
use std::{
    convert::Infallible,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use tempfile::tempdir;
use tokio::{net::TcpListener, sync::Notify};

const BURST_PROMPT: &str = "Burst reply.";
const BURST_CHUNKS: usize = 512;
const BURST_CHUNK: &str = "\u{1F331}0123456789abcde";
const PACED_PROMPT: &str = "Paced reply.";
const PACED_REPLY: &str = "first \u{1F331}second \u{e9}";

#[derive(Default)]
struct StreamRequests {
    submissions: AtomicUsize,
    paced_release: Notify,
}

fn chunk(delta: Value, finish: Option<&str>) -> String {
    format!(
        "data: {}\n\n",
        json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]})
    )
}

async fn burst_model(
    State(requests): State<Arc<StreamRequests>>,
    Json(request): Json<Value>,
) -> ([(header::HeaderName, &'static str); 1], String) {
    let messages = request["messages"].as_array().unwrap();
    assert_eq!(messages.last().unwrap()["content"], BURST_PROMPT);
    requests.submissions.fetch_add(1, Ordering::Relaxed);
    let mut body = String::new();
    for _ in 0..BURST_CHUNKS {
        body.push_str(&chunk(json!({"content": BURST_CHUNK}), None));
    }
    body.push_str(&chunk(json!({}), Some("stop")));
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        format!("{body}data: [DONE]\n\n"),
    )
}

async fn paced_model(
    State(requests): State<Arc<StreamRequests>>,
    Json(request): Json<Value>,
) -> Response {
    let messages = request["messages"].as_array().unwrap();
    assert_eq!(messages.last().unwrap()["content"], PACED_PROMPT);
    requests.submissions.fetch_add(1, Ordering::Relaxed);
    let frames = stream::unfold(0u8, move |step| {
        let requests = requests.clone();
        async move {
            let frame = match step {
                0 => chunk(json!({"content":"first \u{1F331}"}), None),
                1 => {
                    requests.paced_release.notified().await;
                    chunk(json!({"content":"second \u{e9}"}), None)
                }
                2 => chunk(json!({}), Some("stop")),
                3 => "data: [DONE]\n\n".to_owned(),
                _ => return None,
            };
            Some((Ok::<_, Infallible>(Bytes::from(frame)), step + 1))
        }
    });
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        Body::from_stream(frames),
    )
        .into_response()
}

async fn start_stream_model() -> Result<(String, String, Arc<StreamRequests>)> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let origin = format!("http://{}", listener.local_addr()?);
    let requests = Arc::new(StreamRequests::default());
    let model = Router::new()
        .route("/burst/v1/chat/completions", post(burst_model))
        .route("/paced/v1/chat/completions", post(paced_model))
        .with_state(requests.clone());
    tokio::spawn(async move { axum::serve(listener, model).await.unwrap() });
    Ok((
        format!("{origin}/burst/v1"),
        format!("{origin}/paced/v1"),
        requests,
    ))
}

async fn stream_profile() -> Result<(tempfile::TempDir, PathBuf)> {
    let root = tempdir()?;
    let home = Library::open(root.path())?.create_profile(PROFILE)?.path;
    ProfileSettings::update(
        &Library::open(&home)?,
        json!({"memory_provider":"off"}).as_object().unwrap(),
    )?;
    Ok((root, home))
}

#[tokio::test]
async fn a_burst_of_immediate_deltas_keeps_one_session_snapshot() -> Result<()> {
    let (root, home) = stream_profile().await?;
    let (burst_url, _, requests) = start_stream_model().await?;
    let (gateway, _) = start_owner(&home, &burst_url, &home.join("gateway.token")).await?;

    let output = Process::start(discovered_chat(root.path()).arg(BURST_PROMPT))?
        .finish()
        .await?;
    let live = output.records();
    let expected = BURST_CHUNK.repeat(BURST_CHUNKS);

    let snapshots = live
        .iter()
        .filter(|record| record["type"] == "session.resume")
        .count();
    assert_eq!(
        snapshots, 1,
        "a burst the lane can carry needs no recovery snapshot: {live:?}"
    );
    assert!(
        live.iter().all(|record| record["type"] != "session.replay_gap"),
        "the burst overflowed the event lane: {live:?}"
    );

    let deltas: Vec<&Value> = live
        .iter()
        .filter(|record| record["type"] == "message.delta")
        .collect();
    assert!(!deltas.is_empty(), "no streamed delta was printed");
    assert!(deltas.len() <= 8, "the 512 immediate chunks were not batched: {}", deltas.len());
    for delta in &deltas {
        let piece = delta["payload"]["text"].as_str().context("delta text")?;
        assert!(piece.len() <= 4096, "one delta exceeded the 4 KiB batch bound: {}", piece.len());
    }
    let (text, offset) = reconstructed(&deltas, &[])?;
    assert_eq!(text, expected);
    assert_eq!(offset, expected.encode_utf16().count());

    let complete = only_record(&live, "message.complete");
    assert_eq!(complete["payload"]["status"], "complete");
    assert_eq!(complete["payload"]["text"], expected);

    let before = only_record(&live, "session.resume")["seq"]
        .as_u64()
        .context("resume cursor")?;
    let mut previous = before;
    for event in live.iter().filter(|record| record["type"] != "session.resume") {
        if let Some(seq) = event["seq"].as_u64() {
            assert_eq!(seq, previous + 1, "stdout skipped a session event before {event}");
            previous = seq;
        }
    }
    assert_eq!(requests.submissions.load(Ordering::Relaxed), 1, "the prompt was resubmitted");
    stop_owner(&home, gateway).await
}

#[tokio::test]
async fn a_paced_reply_prints_its_first_delta_before_the_rest_arrives() -> Result<()> {
    let (root, home) = stream_profile().await?;
    let (_, paced_url, requests) = start_stream_model().await?;
    let (gateway, _) = start_owner(&home, &paced_url, &home.join("gateway.token")).await?;

    let mut process = Process::start(discovered_chat(root.path()).arg(PACED_PROMPT))?;
    process.record("type", "session.resume").await?;
    let first = process.record("type", "message.delta").await?;
    assert_eq!(first["payload"]["text"], "first \u{1F331}");
    assert_eq!(first["payload"]["offset"], 0);
    requests.paced_release.notify_one();

    let live = process.finish().await?.records();
    let deltas: Vec<&Value> = live
        .iter()
        .filter(|record| record["type"] == "message.delta")
        .collect();
    assert_eq!(
        deltas.len(),
        1,
        "the paced tail is one further delta: {live:?}"
    );
    let (text, offset) = reconstructed(&deltas, &[&first])?;
    assert_eq!(text, PACED_REPLY);
    assert_eq!(offset, PACED_REPLY.encode_utf16().count());
    assert!(
        live.iter().all(|record| record["type"] != "session.replay_gap"),
        "the paced reply reported a gap: {live:?}"
    );
    let complete = only_record(&live, "message.complete");
    assert_eq!(complete["payload"]["text"], PACED_REPLY);
    assert_eq!(requests.submissions.load(Ordering::Relaxed), 1);
    stop_owner(&home, gateway).await
}

/// Concatenate deltas in printed order and prove their UTF-16 offsets are contiguous.
fn reconstructed(records: &[&Value], before: &[&Value]) -> Result<(String, usize)> {
    let mut text = String::new();
    let mut offset = 0usize;
    for delta in before.iter().chain(records.iter()) {
        assert_eq!(delta["payload"]["offset"].as_u64(), Some(offset as u64), "delta offset is not contiguous: {delta}");
        let piece = delta["payload"]["text"].as_str().context("delta text")?;
        offset += piece.encode_utf16().count();
        text.push_str(piece);
    }
    Ok((text, offset))
}
