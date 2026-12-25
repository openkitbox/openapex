//! End-to-end integration tests for `ox-alma` C-group endpoints:
//! - `GET /api/threads/{id}/subagent-messages`
//! - `GET /api/threads/{id}/subagents/live`
//! - `GET /api/threads/{id}/file-writes`
//! - `GET /api/threads/{id}/diff-stats`
//! - `GET/POST/PUT/DELETE /api/memories`, `GET /api/memories/stats`, `POST /api/memories/search`
//! - `GET /api/cron`, `GET /api/cron/jobs`, `POST /api/cron/jobs/{id}/toggle`,
//!   `POST /api/cron/jobs/{id}/run`, `DELETE /api/cron/jobs/{id}`

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use futures_util::stream;
use salvo::conn::Listener as _;
use salvo::prelude::{Depot, Json, Response, Router, Server, TcpListener, affix_state, handler};
use serde_json::{Value, json};
use tokio::sync::Notify;

use ox_alma::AlmaListener;
use ox_automation::store::AutomationStore;
use ox_automation::types::{Action, Info, Status, TimeInfo, Trigger};
use ox_core::config::Config;
use ox_engine::runner::{Chat, ToolRegistry};
use ox_llm::chat_completions::chat::{BoxChatStream, ChatFuture};
use ox_llm::chat_completions::{ChatRequest, StreamEvent};
use ox_schema::event::SessionEventData;
use ox_schema::inbox::{Delivery, Item, UserPayload};
use ox_schema::support::{
    Content, FinishReason, Finite, LocationRef, ModelRef, Prompt, TokenCache, TokenUsage,
};
use ox_server::api::AppState;
use ox_server::build_state_with_home;

struct ScriptedChat {
    reply: String,
    gate: Option<Arc<Notify>>,
    started: Option<Arc<Notify>>,
}

impl Chat for ScriptedChat {
    fn stream_chat<'a>(&'a self, _request: &'a ChatRequest) -> ChatFuture<'a> {
        let reply = self.reply.clone();
        let gate = self.gate.clone();
        let started = self.started.clone();
        Box::pin(async move {
            if let Some(notify) = started {
                notify.notify_waiters();
            }
            if let Some(notify) = gate {
                notify.notified().await;
            }
            let chunks: Vec<_> = vec![
                Ok(StreamEvent::TextDelta(reply)),
                Ok(StreamEvent::Finish {
                    reason: "stop".to_owned(),
                }),
            ];
            Ok(Box::pin(stream::iter(chunks)) as BoxChatStream)
        })
    }
}

#[handler]
async fn serve_custom_models(depot: &mut Depot, res: &mut Response) {
    let body = depot
        .get_typed::<Value>()
        .expect("models payload in depot")
        .clone();
    res.render(Json(body));
}

async fn start_custom_models_server(payload: Value) -> (String, tokio::task::JoinHandle<()>) {
    let tcp = TcpListener::new("127.0.0.1:0")
        .try_bind()
        .await
        .expect("bind mock models");
    let addr = tcp.local_addr().expect("mock models addr");
    let router = Router::new()
        .hoop(affix_state::inject(payload))
        .push(Router::with_path("v1/models").get(serve_custom_models));
    let task = tokio::spawn(async move {
        Server::new(tcp).serve(router).await;
    });
    (format!("http://{addr}"), task)
}

async fn build_test_app(
    chat: Arc<dyn Chat>,
) -> (AppState, tempfile::TempDir, tokio::task::JoinHandle<()>) {
    let dir = tempfile::tempdir();
    let db_path = dir.path().join("ox.db");
    let models_payload = json!({
        "object": "list",
        "data": [
            {
                "id": "test-model",
                "object": "model",
                "owned_by": "mock",
                "context_window": 100000
            }
        ]
    });
    let (mock_base, mock_task) = start_custom_models_server(models_payload).await;
    let raw_toml = format!(
        r#"
db_path = "{}"
default_model = "mock/test-model"
automations = true

[magic_context]
enabled = false

[providers.mock]
base_url = "{mock_base}"
api_key = "test-key"
protocol = "chat_completions"
"#,
        db_path.display()
    );
    let config: Config = toml::from_str(&raw_toml).expect("parse test config");
    let app = build_state_with_home(
        config,
        chat,
        ToolRegistry::with_builtins(),
        dir.path().to_path_buf(),
    )
    .await
    .expect("build_state_with_home");
    (app, dir, mock_task)
}

mod tempfile {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    pub struct TempDir(PathBuf);

    pub fn tempdir() -> TempDir {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("ox-alma-ext-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp test dir");
        TempDir(dir)
    }

    impl TempDir {
        pub fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

async fn append_user_message(app: &AppState, session_id: &str, msg_id: &str, text: &str) {
    app.bus
        .publish(SessionEventData::InboxEnqueued {
            session_id: session_id.to_owned(),
            inbox_id: msg_id.to_owned(),
            item: Item::User {
                payload: UserPayload {
                    prompt: Prompt {
                        text: text.to_owned(),
                        files: None,
                        agents: None,
                        skills: None,
                    },
                    metadata: None,
                },
                delivery: Delivery::Steer,
            },
        })
        .await
        .expect("publish InboxEnqueued");
    app.bus
        .publish(SessionEventData::InboxDelivered {
            session_id: session_id.to_owned(),
            inbox_id: msg_id.to_owned(),
        })
        .await
        .expect("publish InboxDelivered");
}

async fn create_child_session_row(
    app: &AppState,
    parent_id: &str,
    child_id: &str,
    agent: &str,
    title: &str,
) {
    let parent = ox_alma::store::load_session(&app.db, parent_id)
        .await
        .expect("load parent session")
        .expect("parent session exists");
    app.bus
        .publish(SessionEventData::SessionCreated {
            session_id: child_id.to_owned(),
            project_id: parent.project_id,
            location: LocationRef {
                directory: parent.directory,
                workspace_id: None,
            },
            subpath: None,
            parent_id: Some(parent_id.to_owned()),
            slug: child_id.to_owned(),
            title: Some(title.to_owned()),
            agent: Some(agent.to_owned()),
            model: Some(ModelRef {
                provider_id: "mock".to_owned(),
                id: "test-model".to_owned(),
                variant: None,
            }),
            metadata: None,
            permissions: None,
            version: "2".to_owned(),
        })
        .await
        .expect("publish child SessionCreated");
}

async fn wait_for_condition<F>(timeout: Duration, mut pred: F)
where
    F: FnMut() -> bool,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if pred() {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for condition"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn subagent_messages_and_live_snapshots_work_end_to_end() {
    let gate = Arc::new(Notify::new());
    let started = Arc::new(Notify::new());
    let chat = Arc::new(ScriptedChat {
        reply: "subagent done".to_owned(),
        gate: Some(Arc::clone(&gate)),
        started: Some(Arc::clone(&started)),
    });
    let (app, _dir, mock_task) = build_test_app(chat).await;
    let listener = AlmaListener::start("127.0.0.1:0", app.clone(), None)
        .await
        .expect("start listener");
    let base = format!("http://{}", listener.local_addr());
    let client = reqwest::Client::new();

    // Create parent thread via REST.
    let created: Value = client
        .post(format!("{base}/api/threads"))
        .json(&json!({ "title": "Parent Thread" }))
        .send()
        .await
        .expect("create thread")
        .json()
        .await
        .expect("thread json");
    let parent_id = created["id"].as_str().expect("parent id").to_owned();

    // Nonexistent thread returns empty arrays cleanly.
    let missing_msgs: Value = client
        .get(format!("{base}/api/threads/ses_missing/subagent-messages"))
        .send()
        .await
        .expect("get missing subagent-messages")
        .json()
        .await
        .expect("missing subagent-messages json");
    assert_eq!(missing_msgs, json!([]));

    // Create child session and append a message.
    let child_id = "ses_child_subagent_1";
    create_child_session_row(&app, &parent_id, child_id, "explore", "Explore repo").await;
    append_user_message(&app, child_id, "msg_sub_u1", "Investigate routes").await;

    // Fetch subagent-messages: child message appears with parentToolCallId + metadata.
    let sub_msgs: Value = client
        .get(format!("{base}/api/threads/{parent_id}/subagent-messages"))
        .send()
        .await
        .expect("get subagent-messages")
        .json()
        .await
        .expect("subagent-messages json");
    let arr = sub_msgs.as_array().expect("subagent-messages array");
    assert_eq!(arr.len(), 1, "expected 1 subagent message, got {sub_msgs}");
    assert_eq!(arr[0]["id"], "msg_sub_u1");
    assert_eq!(arr[0]["parentToolCallId"], child_id);
    assert_eq!(arr[0]["metadata"]["subagentSessionId"], child_id);
    assert_eq!(arr[0]["metadata"]["subagentAgent"], "explore");

    // Idle child -> subagents/live returns [].
    let live_idle: Value = client
        .get(format!("{base}/api/threads/{parent_id}/subagents/live"))
        .send()
        .await
        .expect("get live idle")
        .json()
        .await
        .expect("live idle json");
    assert_eq!(live_idle, json!([]));

    // Trigger an active run on the child session and wait until stream_chat is entered.
    let started_fut = started.notified();
    app.bus
        .publish(SessionEventData::InboxEnqueued {
            session_id: child_id.to_owned(),
            inbox_id: "msg_sub_u2".to_owned(),
            item: Item::User {
                payload: UserPayload {
                    prompt: Prompt {
                        text: "Run live work".to_owned(),
                        files: None,
                        agents: None,
                        skills: None,
                    },
                    metadata: None,
                },
                delivery: Delivery::Steer,
            },
        })
        .await
        .expect("enqueue child user prompt");
    app.runner
        .dispatch(child_id, "msg_sub_u2")
        .await
        .expect("dispatch child run");
    tokio::time::timeout(Duration::from_secs(5), started_fut)
        .await
        .expect("child chat started");
    wait_for_condition(Duration::from_secs(5), || app.runner.is_active(child_id)).await;

    let live_active: Value = client
        .get(format!("{base}/api/threads/{parent_id}/subagents/live"))
        .send()
        .await
        .expect("get live active")
        .json()
        .await
        .expect("live active json");
    let live_arr = live_active.as_array().expect("live array");
    assert_eq!(
        live_arr.len(),
        1,
        "expected 1 live subagent snapshot, got {live_active}"
    );
    assert_eq!(live_arr[0]["context"]["taskId"], child_id);
    assert_eq!(live_arr[0]["context"]["threadId"], parent_id);
    assert_eq!(live_arr[0]["context"]["parentMessageId"], parent_id);
    assert_eq!(live_arr[0]["context"]["parentToolCallId"], child_id);
    assert_eq!(live_arr[0]["message"]["role"], "assistant");
    assert!(live_arr[0]["lastSeq"].is_u64());

    // Release gate and wait for child to become idle.
    gate.notify_waiters();
    wait_for_condition(Duration::from_secs(5), || !app.runner.is_active(child_id)).await;

    listener.finish().await;
    mock_task.abort();
}

#[tokio::test]
async fn file_writes_and_diff_stats_derive_from_completed_tools() {
    let chat = Arc::new(ScriptedChat {
        reply: "ok".to_owned(),
        gate: None,
        started: None,
    });
    let (app, _dir, mock_task) = build_test_app(chat).await;
    let listener = AlmaListener::start("127.0.0.1:0", app.clone(), None)
        .await
        .expect("start listener");
    let base = format!("http://{}", listener.local_addr());
    let client = reqwest::Client::new();

    // Nonexistent session returns empty shapes cleanly.
    let missing_writes: Value = client
        .get(format!("{base}/api/threads/ses_none/file-writes"))
        .send()
        .await
        .expect("missing writes")
        .json()
        .await
        .expect("missing writes json");
    assert_eq!(missing_writes, json!({ "fileWrites": [] }));

    let missing_stats: Value = client
        .get(format!("{base}/api/threads/ses_none/diff-stats"))
        .send()
        .await
        .expect("missing stats")
        .json()
        .await
        .expect("missing stats json");
    assert_eq!(
        missing_stats,
        json!({ "additions": 0, "deletions": 0, "filesChanged": 0 })
    );

    // Create thread and publish an assistant turn with completed `write` and `edit` tools.
    let created: Value = client
        .post(format!("{base}/api/threads"))
        .json(&json!({ "title": "Artifacts Thread" }))
        .send()
        .await
        .expect("create thread")
        .json()
        .await
        .expect("thread json");
    let thread_id = created["id"].as_str().expect("thread id").to_owned();
    let assistant_id = "msg_asst_tools_1";

    let model = ModelRef {
        provider_id: "mock".to_owned(),
        id: "test-model".to_owned(),
        variant: None,
    };
    app.bus
        .publish(SessionEventData::StepStarted {
            session_id: thread_id.clone(),
            assistant_message_id: assistant_id.to_owned(),
            agent: "build".to_owned(),
            model,
            snapshot: None,
            started: 1_700_000_000_000,
        })
        .await
        .expect("StepStarted");

    // 1) write tool (3 lines) without metadata.files -> tests fallback line counting
    let mut write_input = BTreeMap::new();
    write_input.insert("path".to_owned(), json!("src/hello.rs"));
    write_input.insert(
        "content".to_owned(),
        json!("fn a() {}\nfn b() {}\nfn c() {}\n"),
    );
    app.bus
        .publish(SessionEventData::ToolInputStarted {
            session_id: thread_id.clone(),
            assistant_message_id: assistant_id.to_owned(),
            id: "call_write_1".to_owned(),
            name: "write".to_owned(),
        })
        .await
        .expect("ToolInputStarted write");
    app.bus
        .publish(SessionEventData::ToolCalled {
            session_id: thread_id.clone(),
            assistant_message_id: assistant_id.to_owned(),
            id: "call_write_1".to_owned(),
            input: write_input,
            executed: true,
            state: None,
        })
        .await
        .expect("ToolCalled write");
    app.bus
        .publish(SessionEventData::ToolSuccess {
            session_id: thread_id.clone(),
            assistant_message_id: assistant_id.to_owned(),
            id: "call_write_1".to_owned(),
            content: vec![Content::Text {
                text: "Created file successfully: src/hello.rs".to_owned(),
            }],
            metadata: None,
            executed: true,
            result_state: None,
        })
        .await
        .expect("ToolSuccess write");

    // 2) edit tool (replace 1 middle line with 2 lines -> +2 / -1, unchanged context ignored)
    let mut edit_input = BTreeMap::new();
    edit_input.insert("path".to_owned(), json!("src/lib.rs"));
    edit_input.insert("oldString".to_owned(), json!("ctx1\nold_line\nctx2"));
    edit_input.insert(
        "newString".to_owned(),
        json!("ctx1\nnew_line_1\nnew_line_2\nctx2"),
    );
    edit_input.insert("replaceAll".to_owned(), json!(false));
    app.bus
        .publish(SessionEventData::ToolInputStarted {
            session_id: thread_id.clone(),
            assistant_message_id: assistant_id.to_owned(),
            id: "call_edit_2".to_owned(),
            name: "edit".to_owned(),
        })
        .await
        .expect("ToolInputStarted edit");
    app.bus
        .publish(SessionEventData::ToolCalled {
            session_id: thread_id.clone(),
            assistant_message_id: assistant_id.to_owned(),
            id: "call_edit_2".to_owned(),
            input: edit_input,
            executed: true,
            state: None,
        })
        .await
        .expect("ToolCalled edit");
    app.bus
        .publish(SessionEventData::ToolSuccess {
            session_id: thread_id.clone(),
            assistant_message_id: assistant_id.to_owned(),
            id: "call_edit_2".to_owned(),
            content: vec![Content::Text {
                text: "Edited src/lib.rs".to_owned(),
            }],
            metadata: None,
            executed: true,
            result_state: None,
        })
        .await
        .expect("ToolSuccess edit");

    app.bus
        .publish(SessionEventData::StepEnded {
            session_id: thread_id.clone(),
            assistant_message_id: assistant_id.to_owned(),
            finish: FinishReason::Stop,
            raw_finish: Some("stop".to_owned()),
            provider_state: None,
            cost: Finite::Int(0),
            tokens: TokenUsage {
                input: 10,
                output: 20,
                reasoning: 0,
                cache: TokenCache { read: 0, write: 0 },
                estimated: None,
                reasoning_reported: None,
            },
            snapshot: None,
            files: None,
        })
        .await
        .expect("StepEnded");

    let writes_resp: Value = client
        .get(format!("{base}/api/threads/{thread_id}/file-writes"))
        .send()
        .await
        .expect("get file-writes")
        .json()
        .await
        .expect("file-writes json");
    let file_writes = writes_resp["fileWrites"]
        .as_array()
        .expect("fileWrites array");
    assert_eq!(file_writes.len(), 2, "got {writes_resp}");

    let w = file_writes
        .iter()
        .find(|entry| entry["type"] == "write")
        .expect("write entry");
    assert_eq!(w["filePath"], "src/hello.rs");
    assert_eq!(w["content"], "fn a() {}\nfn b() {}\nfn c() {}\n");
    assert_eq!(w["bytesWritten"], 30);
    assert_eq!(w["toolCallId"], "call_write_1");
    assert_eq!(w["messageId"], assistant_id);
    assert!(w["timestamp"].as_str().is_some());

    let e = file_writes
        .iter()
        .find(|entry| entry["type"] == "edit")
        .expect("edit entry");
    assert_eq!(e["filePath"], "src/lib.rs");
    assert_eq!(e["oldString"], "ctx1\nold_line\nctx2");
    assert_eq!(e["newString"], "ctx1\nnew_line_1\nnew_line_2\nctx2");
    assert_eq!(e["replaceAll"], false);
    assert_eq!(e["toolCallId"], "call_edit_2");
    assert_eq!(e["messageId"], assistant_id);

    let stats_resp: Value = client
        .get(format!("{base}/api/threads/{thread_id}/diff-stats"))
        .send()
        .await
        .expect("get diff-stats")
        .json()
        .await
        .expect("diff-stats json");
    assert_eq!(
        stats_resp,
        json!({
            "additions": 5,
            "deletions": 1,
            "filesChanged": 2,
        })
    );

    listener.finish().await;
    mock_task.abort();
}

#[tokio::test]
async fn memories_crud_stats_and_search_work_end_to_end() {
    let chat = Arc::new(ScriptedChat {
        reply: "ok".to_owned(),
        gate: None,
        started: None,
    });
    let (app, _dir, mock_task) = build_test_app(chat).await;
    let listener = AlmaListener::start("127.0.0.1:0", app.clone(), None)
        .await
        .expect("start listener");
    let base = format!("http://{}", listener.local_addr());
    let client = reqwest::Client::new();

    // Blank content rejected with 400.
    let bad = client
        .post(format!("{base}/api/memories"))
        .json(&json!({ "content": "   " }))
        .send()
        .await
        .expect("post blank memory");
    assert_eq!(bad.status(), reqwest::StatusCode::BAD_REQUEST);

    // Create two memories (one project, one user-scoped).
    let res1 = client
        .post(format!("{base}/api/memories"))
        .json(&json!({
            "content": "Always run cargo clippy with -D warnings in ox",
            "metadata": { "category": "PROJECT_RULES" }
        }))
        .send()
        .await
        .expect("post memory 1");
    assert_eq!(res1.status(), reqwest::StatusCode::CREATED);
    let mem1: Value = res1.json().await.expect("mem1 json");
    let mem1_id = mem1["id"].as_str().expect("mem1 id").to_owned();
    assert_eq!(
        mem1["content"],
        "Always run cargo clippy with -D warnings in ox"
    );
    assert_eq!(mem1["metadata"]["source"], "manual");
    assert_eq!(mem1["metadata"]["category"], "PROJECT_RULES");
    assert!(mem1["userId"].is_null());

    let res2 = client
        .post(format!("{base}/api/memories"))
        .json(&json!({
            "content": "User prefers concise Rust explanations",
            "metadata": { "category": "USER_PROFILE" }
        }))
        .send()
        .await
        .expect("post memory 2");
    assert_eq!(res2.status(), reqwest::StatusCode::CREATED);
    let mem2: Value = res2.json().await.expect("mem2 json");
    let mem2_id = mem2["id"].as_str().expect("mem2 id").to_owned();
    assert_eq!(mem2["userId"], "@user");
    assert_eq!(mem2["metadata"]["owner"], "@user");

    // Flat GET /api/memories returns array of both.
    let flat: Value = client
        .get(format!("{base}/api/memories"))
        .send()
        .await
        .expect("get memories flat")
        .json()
        .await
        .expect("memories flat json");
    let flat_arr = flat.as_array().expect("flat memories array");
    assert_eq!(flat_arr.len(), 2, "got {flat}");

    // Paginated GET /api/memories?limit=1&offset=0 returns { items, total, limit, offset }.
    let page: Value = client
        .get(format!("{base}/api/memories?limit=1&offset=0"))
        .send()
        .await
        .expect("get memories page")
        .json()
        .await
        .expect("memories page json");
    assert_eq!(page["total"], 2);
    assert_eq!(page["limit"], 1);
    assert_eq!(page["offset"], 0);
    assert_eq!(page["items"].as_array().expect("items").len(), 1);

    // GET /api/memories/stats.
    let stats: Value = client
        .get(format!("{base}/api/memories/stats"))
        .send()
        .await
        .expect("get memory stats")
        .json()
        .await
        .expect("memory stats json");
    assert_eq!(stats["total"], 2);
    assert_eq!(stats["bySource"]["manual"], 2);
    assert_eq!(stats["bySource"]["auto"], 0);

    // POST /api/memories/search finds the matching memory.
    let search_res: Value = client
        .post(format!("{base}/api/memories/search"))
        .json(&json!({ "query": "clippy warnings" }))
        .send()
        .await
        .expect("search memories")
        .json()
        .await
        .expect("search json");
    assert_eq!(search_res["rewrittenQuery"], "clippy warnings");
    let hits = search_res["results"].as_array().expect("search results");
    assert!(
        hits.iter().any(|item| item["id"] == mem1_id),
        "expected mem1 in search hits, got {search_res}"
    );

    // PUT /api/memories/{id} updates content & category.
    let put_bad_id = client
        .put(format!("{base}/api/memories/not-a-number"))
        .json(&json!({ "content": "nope" }))
        .send()
        .await
        .expect("put non-numeric id");
    assert_eq!(put_bad_id.status(), reqwest::StatusCode::BAD_REQUEST);

    let put_res = client
        .put(format!("{base}/api/memories/{mem1_id}"))
        .json(&json!({
            "content": "Always run cargo clippy --all-targets with -D warnings",
            "metadata": { "category": "CONSTRAINTS" }
        }))
        .send()
        .await
        .expect("put memory");
    assert_eq!(put_res.status(), reqwest::StatusCode::OK);
    let updated: Value = put_res.json().await.expect("updated memory json");
    assert_eq!(
        updated["content"],
        "Always run cargo clippy --all-targets with -D warnings"
    );
    assert_eq!(updated["metadata"]["category"], "CONSTRAINTS");

    // DELETE /api/memories/{id} archives the memory (204) and removes it from active list.
    let del_res = client
        .delete(format!("{base}/api/memories/{mem1_id}"))
        .send()
        .await
        .expect("delete memory");
    assert_eq!(del_res.status(), reqwest::StatusCode::NO_CONTENT);

    // Deleting again returns 404.
    let del_again = client
        .delete(format!("{base}/api/memories/{mem1_id}"))
        .send()
        .await
        .expect("delete memory again");
    assert_eq!(del_again.status(), reqwest::StatusCode::NOT_FOUND);

    // Only mem2 remains active.
    let remaining: Value = client
        .get(format!("{base}/api/memories"))
        .send()
        .await
        .expect("list remaining")
        .json()
        .await
        .expect("remaining json");
    let remaining_arr = remaining.as_array().expect("remaining array");
    assert_eq!(remaining_arr.len(), 1);
    assert_eq!(remaining_arr[0]["id"], mem2_id);

    listener.finish().await;
    mock_task.abort();
}

#[tokio::test]
async fn cron_jobs_list_toggle_run_and_delete_work_end_to_end() {
    let chat = Arc::new(ScriptedChat {
        reply: "ok".to_owned(),
        gate: None,
        started: None,
    });
    let (app, dir, mock_task) = build_test_app(chat).await;
    let listener = AlmaListener::start("127.0.0.1:0", app.clone(), None)
        .await
        .expect("start listener");
    let base = format!("http://{}", listener.local_addr());
    let client = reqwest::Client::new();

    // Insert an automation via the single producer AutomationStore.
    let now = ox_schema::id::now_millis();
    let job_id = "aut_test_cron_1";
    let info = Info {
        id: job_id.to_owned(),
        name: "Nightly Audit".to_owned(),
        project_id: "proj_test".to_owned(),
        session_id: None,
        directory: dir.path().to_string_lossy().into_owned(),
        trigger: Trigger::Cron {
            cron: "0 2 * * *".to_owned(),
            tz: Some("UTC".to_owned()),
        },
        tz: "UTC".to_owned(),
        action: Action::Prompt {
            prompt: "Audit dependencies".to_owned(),
            to: None,
        },
        expires_at: None,
        status: Status::Active,
        next_due_at: Some(now + 60_000),
        run_count: 3,
        last_run_at: Some(now - 60_000),
        last_outcome: Some(ox_automation::types::Outcome::Fired),
        last_output: Some("all green".to_owned()),
        timeout: Some("90s".to_owned()),
        running: None,
        state: None,
        time: TimeInfo {
            created: now - 120_000,
            updated: now - 60_000,
        },
    };
    AutomationStore::new(&app.db)
        .insert(&info)
        .await
        .expect("insert automation");

    // Both GET /api/cron/jobs and alias GET /api/cron return the mapped CronJobRecord.
    for path in ["/api/cron/jobs", "/api/cron"] {
        let jobs: Value = client
            .get(format!("{base}{path}"))
            .send()
            .await
            .expect("list cron jobs")
            .json()
            .await
            .expect("cron jobs json");
        let arr = jobs.as_array().expect("jobs array");
        assert_eq!(arr.len(), 1, "path {path} got {jobs}");
        assert_eq!(arr[0]["id"], job_id);
        assert_eq!(arr[0]["name"], "Nightly Audit");
        assert_eq!(arr[0]["scheduleType"], "cron");
        assert_eq!(arr[0]["schedule"], "0 2 * * *");
        assert_eq!(arr[0]["executionMode"], "isolated");
        assert_eq!(arr[0]["enabled"], true);
        assert_eq!(arr[0]["runCount"], 3);
        assert_eq!(arr[0]["lastRunResult"], "all green");
        assert_eq!(arr[0]["running"], false);
        assert_eq!(arr[0]["payload"]["agentTurn"], "Audit dependencies");
        assert_eq!(arr[0]["payload"]["timezone"], "UTC");
        assert_eq!(arr[0]["payload"]["timeoutSeconds"], 90);
        assert!(arr[0]["nextRunAt"].as_str().is_some());
        assert!(arr[0]["lastRunAt"].as_str().is_some());
    }

    // POST /api/cron/jobs/{id}/toggle pauses the job.
    let paused: Value = client
        .post(format!("{base}/api/cron/jobs/{job_id}/toggle"))
        .send()
        .await
        .expect("toggle pause")
        .json()
        .await
        .expect("paused json");
    assert_eq!(paused["enabled"], false);

    // Running a paused job returns 400 Bad Request from single producer.
    let run_paused = client
        .post(format!("{base}/api/cron/jobs/{job_id}/run"))
        .send()
        .await
        .expect("run paused job");
    assert_eq!(run_paused.status(), reqwest::StatusCode::BAD_REQUEST);

    // Toggle again resumes the job.
    let resumed: Value = client
        .post(format!("{base}/api/cron/jobs/{job_id}/toggle"))
        .send()
        .await
        .expect("toggle resume")
        .json()
        .await
        .expect("resumed json");
    assert_eq!(resumed["enabled"], true);

    // Nonexistent job returns 404.
    let missing_run = client
        .post(format!("{base}/api/cron/jobs/aut_missing/run"))
        .send()
        .await
        .expect("run missing job");
    assert_eq!(missing_run.status(), reqwest::StatusCode::NOT_FOUND);

    // DELETE /api/cron/jobs/{id} returns 204 and removes it.
    let deleted = client
        .delete(format!("{base}/api/cron/jobs/{job_id}"))
        .send()
        .await
        .expect("delete job");
    assert_eq!(deleted.status(), reqwest::StatusCode::NO_CONTENT);

    // Subsequent list is empty and second delete returns 404.
    let after: Value = client
        .get(format!("{base}/api/cron/jobs"))
        .send()
        .await
        .expect("list after delete")
        .json()
        .await
        .expect("after delete json");
    assert_eq!(after, json!([]));

    let del_missing = client
        .delete(format!("{base}/api/cron/jobs/{job_id}"))
        .send()
        .await
        .expect("delete missing job");
    assert_eq!(del_missing.status(), reqwest::StatusCode::NOT_FOUND);

    listener.finish().await;
    mock_task.abort();
}
