//! Private native learn/refine commands, exercised against a loopback provider.
#[path = "skill_commands/reviews.rs"]
mod reviews;

use axum::{
    Json, Router,
    body::Body,
    http::header,
    response::{IntoResponse, Response},
    routing::post,
};
use mercury_engine::{managed_skills::Store, settings::ProfileSettings};
use mercury_gateway::{
    client::{ClientMessage, ClientOptions, GatewayClient},
    owner,
};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::TcpListener,
    process::{Child, Command},
    task::JoinHandle,
    time::timeout,
};

const SKILL: &str = "---\nname: test-procedure\ndescription: Test procedure\n---\n\nSteps here.";
const REFINEMENT: &str =
    "---\nname: test-procedure\ndescription: Test procedure\n---\n\nA lesson from completed work.";

struct Provider {
    url: String,
    requests: Arc<Mutex<Vec<Value>>>,
    task: JoinHandle<()>,
}
impl Drop for Provider {
    fn drop(&mut self) {
        self.task.abort();
    }
}
impl Provider {
    async fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&requests);
        let task = tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new().route(
                    "/v1/chat/completions",
                    post(move |Json(req): Json<Value>| {
                        let captured = Arc::clone(&captured);
                        async move { respond(req, captured) }
                    }),
                ),
            )
            .await
            .unwrap();
        });
        Self {
            url,
            requests,
            task,
        }
    }
}
fn respond(req: Value, captured: Arc<Mutex<Vec<Value>>>) -> Response {
    let messages = req["messages"].as_array().unwrap();
    let last = messages.last().unwrap();
    let text = last["content"].as_str().unwrap_or_default();
    let draft = serde_json::from_str::<Value>(text)
        .ok()
        .filter(|body| body["task"].is_string());
    let answer = if let Some(draft) = draft {
        assert_eq!(
            messages.len(),
            2,
            "draft should use only system and scoped source"
        );
        assert_eq!(messages[0]["role"], "system");
        assert!(messages[0]["content"].as_str().unwrap().contains("within 84 characters"));
        assert_eq!(messages[1]["role"], "user");
        assert!(
            req["tools"].is_null() || req["tools"].as_array().is_some_and(Vec::is_empty),
            "draft must not expose callable tools"
        );
        captured.lock().unwrap().push(req.clone());
        if draft["source"]["material"] == "fixture malformed draft" {
            "Provider did not return a draft".to_owned()
        } else if draft["task"] == "learn" {
            assert!(
                draft["source"]["references"]
                    .as_str()
                    .unwrap()
                    .contains("fixture selected source")
            );
            json!({"operations":[{"name":"test-procedure","action":"create","files":[{"action":"put","path":"SKILL.md","content":SKILL},{"action":"put","path":"references/example.md","content":"A supporting example"}]}]}).to_string()
        } else {
            assert_eq!(draft["target"]["files"]["SKILL.md"], SKILL);
            assert_eq!(
                draft["target"]["files"]["references/example.md"],
                "A supporting example"
            );
            json!({"operations":[{"name":"test-procedure","action":"edit","files":[
                {"action":"put","path":"SKILL.md","content":REFINEMENT},
                {"action":"put","path":"references/checklist.md","content":"Check the report"}
            ]}]}).to_string()
        }
    } else if text == "fixture ordinary prompt" {
        "fixture final answer".to_owned()
    } else if last["tool_call_id"] == "discover" {
        assert!(
            text.contains("test-procedure"),
            "approved skill absent from fresh session: {text}"
        );
        return use_skill_tool(
            "read-procedure",
            "skill_view",
            json!({"name":"managed:test-procedure"}),
        );
    } else if last["tool_call_id"] == "read-procedure" {
        assert!(text.contains("A lesson from completed work."), "{text}");
        "Read the approved procedure".to_owned()
    } else {
        assert_eq!(text, "fixture discover");
        return use_skill_tool("discover", "skills_list", json!({}));
    };
    let event = json!({"choices":[{"index":0,"delta":{"content":answer},"finish_reason":"stop"}]});
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        Body::from(format!("data: {event}\n\ndata: [DONE]\n\n")),
    )
        .into_response()
}

fn use_skill_tool(id: &str, name: &str, arguments: Value) -> Response {
    let delta = json!({"tool_calls":[{"index":0,"id":id,"function":{"name":name,"arguments":arguments.to_string()}}]});
    let event = json!({"choices":[{"index":0,"delta":delta,"finish_reason":"tool_calls"}]});
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        Body::from(format!("data: {event}\n\ndata: [DONE]\n\n")),
    )
        .into_response()
}
struct Gateway {
    process: Child,
    home: std::path::PathBuf,
}
impl Gateway {
    async fn start(home: &Path, provider: &Provider) -> Self {
        ProfileSettings::update(
            home,
            &serde_json::Map::from_iter([
                ("skill_tools".into(), json!(true)),
                ("approval_mode".into(), json!("off")),
            ]),
        )
        .unwrap();
        let mut process = Command::new(env!("CARGO_BIN_EXE_mercury-gateway"))
            .args(["gateway", "run", "--port", "0", "--data-dir"])
            .arg(home)
            .env("MERCURY_BASE_URL", &provider.url)
            .env("MERCURY_MODEL", "skill-command-fixture")
            .env("MERCURY_API_KEY", "")
            .env("MERCURY_MCP_URL", "")
            .env_remove("MERCURY_PROVIDER_KIND")
            .env_remove("MERCURY_CLIPROXYAPI_SETTINGS")
            .env_remove("APPIMAGE")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut line = String::new();
        timeout(
            Duration::from_secs(30),
            BufReader::new(process.stdout.take().unwrap()).read_line(&mut line),
        )
        .await
        .unwrap()
        .unwrap();
        Self {
            process,
            home: home.to_owned(),
        }
    }
    async fn connect(
        &self,
    ) -> (
        GatewayClient,
        tokio::sync::broadcast::Receiver<ClientMessage>,
    ) {
        let client = GatewayClient::new(ClientOptions::default());
        let events = client.subscribe();
        owner::discover(&self.home)
            .await
            .unwrap()
            .unwrap()
            .connect(&client)
            .await
            .unwrap();
        (client, events)
    }
    async fn shutdown(mut self) {
        owner::discover(&self.home)
            .await
            .unwrap()
            .unwrap()
            .stop()
            .await
            .unwrap();
        assert!(
            timeout(Duration::from_secs(30), self.process.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
    }
}
async fn turn(
    client: &GatewayClient,
    events: &mut tokio::sync::broadcast::Receiver<ClientMessage>,
    sid: &str,
    id: &str,
    text: &str,
) {
    client
        .request(
            "prompt.submit",
            json!({"session_id":sid,"submission_id":id,"text":text}),
        )
        .await
        .unwrap();
    timeout(Duration::from_secs(30), async {
        loop {
            if let ClientMessage::Event(event) = events.recv().await.unwrap()
                && event["type"] == "message.complete"
            {
                assert_eq!(event["payload"]["status"], "complete");
                break;
            }
        }
    })
    .await
    .unwrap();
}

async fn decide_refinement(gateway: &Gateway, proposal: &Value, approve: bool) {
    let (reviewer, _) = gateway.connect().await;
    let detail = reviewer
        .request("skill.review.get", json!({"proposal_id": proposal["id"]}))
        .await
        .unwrap();
    assert_eq!(detail["status"], "pending");
    assert_eq!(detail["origin"], "refined");
    assert_eq!(detail["revision"], proposal["revision"]);
    assert_eq!(
        detail["changes"],
        json!([{
            "name": "test-procedure", "base_revision": 1, "before_archived": false,
            "archived": false,
            "changed_files": [
                {"path": "SKILL.md", "before": SKILL, "after": REFINEMENT},
                {"path": "references/checklist.md", "before": null, "after": "Check the report"}
            ]
        }])
    );
    let active = Store::new(&gateway.home)
        .read_snapshot("test-procedure")
        .unwrap();
    assert_eq!(active.skill.revision, 1);
    assert_eq!(active.files["SKILL.md"], SKILL);
    assert!(!active.files.contains_key("references/checklist.md"));
    let method = if approve {
        "skill.review.approve"
    } else {
        "skill.review.reject"
    };
    let settled = reviewer
        .request(
            method,
            json!({
                "proposal_id":detail["id"], "expected_revision":detail["revision"]
            }),
        )
        .await
        .unwrap();
    assert_eq!(settled["id"], proposal["id"]);
    assert_eq!(
        settled["status"],
        if approve { "approved" } else { "rejected" }
    );
    reviewer.close();
}

#[tokio::test]
async fn private_commands_stage_review_without_changing_transcript_and_replay() {
    let provider = Provider::start().await;
    let home = TempDir::new().unwrap();
    std::fs::write(home.path().join("config.yaml"), "skills:\n  index_desc_limit: 84\n").unwrap();
    std::fs::write(home.path().join("source.txt"), "fixture selected source").unwrap();
    std::fs::write(home.path().join("binary.dat"), b"contents\0here").unwrap();
    std::fs::write(home.path().join("large.txt"), vec![b'x'; 410 * 1024]).unwrap();
    let gateway = Gateway::start(home.path(), &provider).await;
    let (client, mut events) = gateway.connect().await;
    let catalog = client.request("commands.catalog", json!({})).await.unwrap();
    assert!(catalog["commands"].get("/learn").is_some());
    assert!(catalog["commands"].get("/refine").is_some());
    let session = client
        .request("session.create", json!({"source":"tui","cwd":home.path()}))
        .await
        .unwrap();
    let sid = session["session_id"].as_str().unwrap();
    let before = client
        .request("session.history", json!({"session_id":sid}))
        .await
        .unwrap();
    let empty = client
        .request("slash.exec", json!({"session_id":sid,"command":"/refine"}))
        .await
        .unwrap_err();
    assert_eq!(empty.reason(), Some("invalid_params"));
    for source in ["binary.dat", "large.txt", "missing.txt"] {
        let error = client
            .request(
                "slash.exec",
                json!({
                    "session_id":sid,"command":format!("/learn @file:{source}")
                }),
            )
            .await
            .unwrap_err();
        assert_eq!(error.reason(), Some("invalid_params"), "{error}");
    }
    assert!(provider.requests.lock().unwrap().is_empty());
    let command = json!({
        "session_id":sid,
        "command":"/learn fixture learn material @file:source.txt\nLiteral example @file:missing.txt",
        "request_id":"learn-fixture",
    });
    let draft = client.request("slash.exec", command.clone()).await.unwrap();
    assert_eq!(draft["result"]["status"], "pending", "{draft}");
    let review = draft["result"]["review"].clone();
    let id = review["id"].as_str().unwrap();
    let detail = client
        .request("skill.review.get", json!({"proposal_id":id}))
        .await
        .unwrap();
    assert!(detail["changes"].to_string().contains("Steps here."));
    assert_eq!(
        client
            .request("session.history", json!({"session_id":sid}))
            .await
            .unwrap()["count"],
        before["count"]
    );
    let replay = client.request("slash.exec", command.clone()).await.unwrap();
    assert_eq!(replay["result"]["review"], review);
    let mismatch = client.request("slash.exec", json!({"session_id":sid,"command":"/learn different source","request_id":"learn-fixture"})).await.unwrap_err();
    assert_eq!(mismatch.reason(), Some("admission_conflict"));
    assert_eq!(provider.requests.lock().unwrap().len(), 1);
    let approved = client
        .request(
            "skill.review.approve",
            json!({"proposal_id":id,"expected_revision":review["revision"]}),
        )
        .await
        .unwrap();
    assert_eq!(approved["status"], "approved");
    assert_eq!(
        Store::new(home.path()).list(false).unwrap()[0].name,
        "test-procedure"
    );
    turn(
        &client,
        &mut events,
        sid,
        "ordinary",
        "fixture ordinary prompt",
    )
    .await;
    let before_refine = client
        .request("session.history", json!({"session_id":sid}))
        .await
        .unwrap();
    let refine = client
        .request(
            "slash.exec",
            json!({"session_id":sid,"command":"/refine --skill test-procedure fixture focus"}),
        )
        .await
        .unwrap();
    assert_eq!(refine["result"]["status"], "pending", "{refine}");
    let refined_review = &refine["result"]["review"];
    decide_refinement(&gateway, refined_review, false).await;
    assert_eq!(
        Store::new(home.path())
            .read("test-procedure", None, false)
            .unwrap()
            .content,
        SKILL
    );
    assert_eq!(
        client
            .request("session.history", json!({"session_id":sid}))
            .await
            .unwrap()["count"],
        before_refine["count"]
    );
    {
        let requests = provider.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let source = requests[1]["messages"][1]["content"].as_str().unwrap();
        assert!(source.contains("fixture ordinary prompt"), "{source}");
        assert!(source.contains("fixture final answer"), "{source}");
    }
    client.close();
    gateway.shutdown().await;
    let gateway = Gateway::start(home.path(), &provider).await;
    let (reopened, _) = gateway.connect().await;
    let rejected = reopened.request("skill.review.get", json!({
        "proposal_id":refined_review["id"]
    })).await.unwrap();
    assert_eq!(rejected["status"], "rejected");
    assert_eq!(rejected["revision"], refined_review["revision"]);
    reopened
        .request("session.resume", json!({"session_id":sid}))
        .await
        .unwrap();
    let replay = reopened.request("slash.exec", command).await.unwrap();
    assert_eq!(replay["result"]["review"]["id"], id);
    assert_eq!(replay["result"]["status"], "approved");
    assert_eq!(provider.requests.lock().unwrap().len(), 2);
    let invalid = reopened
        .request(
            "slash.exec",
            json!({
                "session_id":sid,"command":"/learn fixture malformed draft"
            }),
        )
        .await
        .unwrap_err();
    assert_eq!(invalid.reason(), Some("invalid_skill_draft"));
    assert!(Store::new(home.path()).reviews().unwrap().is_empty());
    let refinement = reopened
        .request(
            "slash.exec",
            json!({
                "session_id":sid,"command":"/refine --skill test-procedure fixture focus"
            }),
        )
        .await
        .unwrap();
    let review = &refinement["result"]["review"];
    assert_ne!(review["id"], refined_review["id"]);
    decide_refinement(&gateway, review, true).await;
    reopened.close();
    gateway.shutdown().await;

    let gateway = Gateway::start(home.path(), &provider).await;
    let (reopened, mut events) = gateway.connect().await;
    let approved = reopened.request("skill.review.get", json!({
        "proposal_id":review["id"]
    })).await.unwrap();
    assert_eq!(approved["status"], "approved");
    assert_eq!(approved["revision"], review["revision"]);
    let query = json!({"name":"test-procedure"});
    let before_read = reopened
        .request("skill.learning.graph", query.clone())
        .await
        .unwrap();
    let skill = &before_read["skills"][0];
    assert_eq!(skill["source"], "managed");
    assert_eq!(skill["origin"], "user_taught");
    assert_eq!(skill["revision"], "2");
    assert_eq!(skill["revisions"].as_array().unwrap().len(), 2);
    assert_eq!(skill["revisions"][0]["session_id"], sid);
    assert_eq!(skill["revisions"][1]["review_id"], review["id"]);
    assert_eq!(skill["revisions"][1]["session_id"], sid);
    assert_eq!(skill["revisions"][1]["origin"], "refined");
    assert_eq!(skill["revisions"][1]["preceding_revision"], "1");
    assert_eq!(skill["usage"], json!([]));
    let fresh = reopened
        .request("session.create", json!({"source":"tui"}))
        .await
        .unwrap();
    turn(
        &reopened,
        &mut events,
        fresh["session_id"].as_str().unwrap(),
        "discover",
        "fixture discover",
    )
    .await;
    let after_read = reopened
        .request("skill.learning.graph", query)
        .await
        .unwrap();
    let usage = after_read["skills"][0]["usage"].as_array().unwrap();
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0]["revision"], "2");
    assert_eq!(usage[0]["read_count"], 1);
    let rollback = reopened.request("skill.rollback", json!({
        "name":"test-procedure","revision":1
    })).await.unwrap();
    assert_eq!(rollback["status"], "pending");
    reopened.close();
    gateway.shutdown().await;
    approve_rollback_after_restart(home.path(), &provider, &rollback, [&rejected, &approved]).await;
}

async fn approve_rollback_after_restart(
    home: &Path,
    provider: &Provider,
    rollback: &Value,
    decisions: [&Value; 2],
) {
    use mercury_engine::managed_skills::{FileEdit, Operation, SkillAction};
    let gateway = Gateway::start(home, provider).await;
    let (reviewer, _) = gateway.connect().await;
    let detail = reviewer
        .request(
            "skill.review.get",
            json!({
                "proposal_id":rollback["id"]
            }),
        )
        .await
        .unwrap();
    assert_eq!(detail["status"], "pending");
    assert_eq!(detail["revision"], rollback["revision"]);
    assert_eq!(detail["changes"][0]["base_revision"], 2);
    assert_eq!(
        detail["changes"][0]["changed_files"],
        json!([
            {"path":"SKILL.md","before":REFINEMENT,"after":SKILL},
            {"path":"references/checklist.md","before":"Check the report","after":null}
        ])
    );
    let prior = Store::new(home).read_snapshot("test-procedure").unwrap();
    assert_eq!(prior.files["SKILL.md"], REFINEMENT);
    assert_eq!(prior.files["references/checklist.md"], "Check the report");

    // A separate guide approved while the rollback waits must survive that rollback.
    let store = Store::new(home);
    let other = store
        .propose(vec![Operation {
            name: "unrelated".into(),
            action: SkillAction::Create,
            expected_revision: None,
            files: vec![FileEdit::Put {
                path: "SKILL.md".into(),
                content: SKILL.replace("test-procedure", "unrelated"),
            }],
        }])
        .unwrap();
    store.resolve(&other.id, &other.revision, true).unwrap();
    let unchanged = store.read_snapshot("unrelated").unwrap();

    reviewer
        .request(
            "skill.review.approve",
            json!({
                "proposal_id":detail["id"], "expected_revision":detail["revision"]
            }),
        )
        .await
        .unwrap();
    reviewer.close();
    gateway.shutdown().await;

    let gateway = Gateway::start(home, provider).await;
    let (reader, _) = gateway.connect().await;
    for decision in decisions {
        let retained = reader
            .request("skill.review.get", json!({"proposal_id": decision["id"]}))
            .await
            .unwrap();
        assert_eq!(&retained, decision);
    }
    let settled = reader
        .request("skill.review.get", json!({"proposal_id": rollback["id"]}))
        .await
        .unwrap();
    assert_eq!(settled["status"], "approved");
    assert_eq!(settled["revision"], rollback["revision"]);
    assert_eq!(settled["changes"], detail["changes"]);
    let graph = reader
        .request("skill.learning.graph", json!({"name": "test-procedure"}))
        .await
        .unwrap();
    let skill = &graph["skills"][0];
    assert_eq!(skill["origin"], "user_taught");
    assert_eq!(skill["revision"], "3");
    assert_eq!(skill["revisions"][2]["review_id"], rollback["id"]);
    assert_eq!(skill["revisions"][2]["preceding_revision"], "2");
    reader.close();
    gateway.shutdown().await;

    let store = Store::new(home);
    let independent = store.read_snapshot("unrelated").unwrap();
    assert_eq!(independent.skill.revision, unchanged.skill.revision);
    assert_eq!(independent.skill.origin, unchanged.skill.origin);
    assert_eq!(independent.files, unchanged.files);

    let restored = store.read_snapshot("test-procedure").unwrap();
    assert_eq!(restored.skill.revision, 3);
    assert_eq!(restored.skill.origin, "user_taught");
    assert_eq!(restored.files.len(), 2);
    assert_eq!(restored.files["SKILL.md"], SKILL);
    assert_eq!(
        restored.files["references/example.md"],
        "A supporting example"
    );
}
