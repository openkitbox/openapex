use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use ox_core::event_bus::EventBus;
use ox_db::Db;
use ox_schema::event::{InterruptReason, SessionEventData};
use ox_schema::inbox::{Item, SyntheticPayload};
use ox_schema::message::{
    AssistantContent, AssistantMessage, AssistantTime, IdleOutcome, Message, TimeCreated,
};
use ox_schema::support::{FinishReason, LocationRef, ModelRef};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio::time;
use tokio_util::sync::CancellationToken;

use crate::contract::{
    AdmissionGate, Closing, ExecutionAdmission, Tool, ToolContext, ToolRegistry,
};
use crate::jobs::{JobFilter, JobStatus, Jobs};
use crate::review::{ReviewClassification, ReviewReport, ReviewVerdict};
use crate::scope::{ScopeStatus, WriteBlockReason};

use super::backfill::{
    LiveNotice, PendingChild, backfill_plan, deliver_live_notice, pending_children,
};
use super::input::requested_agent;
use super::output::{
    ChildOutcome, NoticeSpec, STATUS_CANCELLED, STATUS_COMPLETED, STATUS_ERROR, child_outcome,
    completion_item, completion_state_text, envelope,
};
use super::{
    Reclaim, SPAWN_PREFIX, STEER_PREFIX, SettledTail, SubagentHandle, SubagentSpawner,
    SubagentTool, WaitIdle,
};

struct PauseGate {
    target: String,
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

#[derive(Default)]
struct MockState {
    active: HashSet<String>,
    dispatched: Vec<(String, String)>,
    interrupted: Vec<String>,
    reclaimed: Vec<String>,
    tails: HashMap<String, Vec<Message>>,
    dispatch_pause: Option<PauseGate>,
    reclaim_pause: Option<PauseGate>,
    fail_dispatch_once: HashSet<String>,
    hold_active_on_interrupt: bool,
}

struct MockSpawner {
    db: Db,
    bus: EventBus,
    gate: AdmissionGate,
    state: Mutex<MockState>,
    changed: Notify,
    auto_activate_children: bool,
}

impl MockSpawner {
    fn new(db: Db, bus: EventBus) -> Arc<Self> {
        Arc::new(Self {
            db,
            bus,
            gate: AdmissionGate::default(),
            state: Mutex::new(MockState::default()),
            changed: Notify::new(),
            auto_activate_children: true,
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, MockState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn dispatches_for(&self, session_id: &str) -> Vec<String> {
        self.lock()
            .dispatched
            .iter()
            .filter(|(id, _)| id == session_id)
            .map(|(_, inbox_id)| inbox_id.clone())
            .collect()
    }

    fn was_interrupted(&self, session_id: &str) -> bool {
        self.lock().interrupted.iter().any(|id| id == session_id)
    }

    fn reclaimed_count(&self, session_id: &str) -> usize {
        self.lock()
            .reclaimed
            .iter()
            .filter(|id| id.as_str() == session_id)
            .count()
    }

    fn pause_dispatch_once(&self, target: &str) -> (Arc<Notify>, Arc<Notify>) {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        self.lock().dispatch_pause = Some(PauseGate {
            target: target.to_owned(),
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        });
        (entered, release)
    }

    fn fail_dispatch_once(&self, target: &str) {
        self.lock().fail_dispatch_once.insert(target.to_owned());
    }

    fn pause_reclaim_once(&self, target: &str) -> (Arc<Notify>, Arc<Notify>) {
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        self.lock().reclaim_pause = Some(PauseGate {
            target: target.to_owned(),
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        });
        (entered, release)
    }

    fn take_dispatch_pause(&self, session_id: &str) -> Option<(Arc<Notify>, Arc<Notify>)> {
        let mut state = self.lock();
        if state
            .dispatch_pause
            .as_ref()
            .is_some_and(|gate| gate.target == session_id)
        {
            let gate = state.dispatch_pause.take()?;
            Some((gate.entered, gate.release))
        } else {
            None
        }
    }

    fn take_reclaim_pause(&self, session_id: &str) -> Option<(Arc<Notify>, Arc<Notify>)> {
        let mut state = self.lock();
        if state
            .reclaim_pause
            .as_ref()
            .is_some_and(|gate| gate.target == session_id)
        {
            let gate = state.reclaim_pause.take()?;
            Some((gate.entered, gate.release))
        } else {
            None
        }
    }

    async fn finish_child(&self, child_id: &str, reply: Option<&str>) -> anyhow::Result<()> {
        let mut messages: Vec<Message> = Vec::new();
        if let Some(reply) = reply {
            messages.push(assistant_text_message(reply));
        }
        messages.push(Message::Idle {
            id: ox_schema::id::id("msg"),
            metadata: None,
            time: TimeCreated { created: 2_000 },
            outcome: IdleOutcome::Succeeded,
            error: None,
        });
        self.bus
            .publish(SessionEventData::ExecutionSucceeded {
                session_id: child_id.to_owned(),
            })
            .await?;
        {
            let mut state = self.lock();
            state.tails.insert(child_id.to_owned(), messages);
            state.active.remove(child_id);
        }
        self.changed.notify_waiters();
        Ok(())
    }
}

impl SubagentSpawner for MockSpawner {
    fn try_admit(&self) -> Result<ExecutionAdmission, Closing> {
        self.gate.try_admit()
    }

    fn is_closing(&self) -> bool {
        self.gate.is_closed()
    }

    fn dispatch<'a>(
        &'a self,
        session_id: &'a str,
        inbox_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>> {
        Box::pin(async move {
            if let Some((entered, release)) = self.take_dispatch_pause(session_id) {
                let released = release.notified();
                tokio::pin!(released);
                released.as_mut().enable();
                entered.notify_waiters();
                released.await;
            }
            let is_child = has_parent(&self.db, session_id).await?;
            {
                let mut state = self.lock();
                if state.fail_dispatch_once.remove(session_id) {
                    return Err(anyhow::anyhow!("mock dispatch failed"));
                }
                state
                    .dispatched
                    .push((session_id.to_owned(), inbox_id.to_owned()));
                if self.auto_activate_children && is_child {
                    state.active.insert(session_id.to_owned());
                }
            }
            self.changed.notify_waiters();
            Ok(())
        })
    }

    fn is_active(&self, session_id: &str) -> bool {
        self.lock().active.contains(session_id)
    }

    fn wait_idle<'a>(&'a self, session_id: &'a str) -> WaitIdle<'a> {
        Box::pin(async move {
            loop {
                let notified = self.changed.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if !self.is_active(session_id) {
                    return;
                }
                notified.await;
            }
        })
    }

    fn interrupt(&self, session_id: &str) -> bool {
        let was_active = {
            let mut state = self.lock();
            state.interrupted.push(session_id.to_owned());
            if state.hold_active_on_interrupt {
                return state.active.contains(session_id);
            }
            let removed = state.active.remove(session_id);
            if removed {
                state.tails.insert(
                    session_id.to_owned(),
                    vec![Message::Idle {
                        id: ox_schema::id::id("msg"),
                        metadata: None,
                        time: TimeCreated { created: 2_000 },
                        outcome: IdleOutcome::Interrupted,
                        error: None,
                    }],
                );
            }
            removed
        };
        if was_active {
            let bus = self.bus.clone();
            let target = session_id.to_owned();
            tokio::spawn(async move {
                if let Err(error) = bus
                    .publish(SessionEventData::ExecutionInterrupted {
                        session_id: target,
                        reason: InterruptReason::User,
                    })
                    .await
                {
                    tracing::warn!(%error, "mock interrupt event failed");
                }
            });
        }
        self.changed.notify_waiters();
        was_active
    }

    fn reclaim<'a>(&'a self, session_id: &'a str) -> Reclaim<'a> {
        Box::pin(async move {
            if let Some((entered, release)) = self.take_reclaim_pause(session_id) {
                let released = release.notified();
                tokio::pin!(released);
                released.as_mut().enable();
                entered.notify_waiters();
                released.await;
            }
            self.lock().reclaimed.push(session_id.to_owned());
            self.changed.notify_waiters();
        })
    }

    fn settled_tail<'a>(&'a self, session_id: &'a str) -> SettledTail<'a> {
        Box::pin(async move {
            Ok(self
                .lock()
                .tails
                .get(session_id)
                .cloned()
                .unwrap_or_default())
        })
    }

    fn resolve_model(&self, model: &ModelRef) -> Result<ModelRef, String> {
        Ok(model.clone())
    }
}

fn assistant_text_message(text: &str) -> Message {
    Message::Assistant(Box::new(AssistantMessage {
        id: ox_schema::id::id("msg"),
        metadata: None,
        time: AssistantTime {
            created: 1_500,
            streamed: None,
            completed: Some(1_600),
        },
        agent: "explore".to_owned(),
        model: ModelRef {
            id: "mock-model".to_owned(),
            provider_id: "mock-provider".to_owned(),
            variant: None,
        },
        content: vec![AssistantContent::Text {
            text: text.to_owned(),
            state: None,
        }],
        snapshot: None,
        finish: Some(FinishReason::Stop),
        raw_finish: None,
        provider_state: None,
        cost: None,
        tokens: None,
        error: None,
        retry: None,
    }))
}

async fn has_parent(db: &Db, session_id: &str) -> anyhow::Result<bool> {
    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare("SELECT parent_id FROM session_v2 WHERE id = ?1")
        .await?;
    let Some(row) = ox_db::optional(&mut stmt, (session_id,)).await? else {
        return Ok(false);
    };
    Ok(row.get::<Option<String>>(0)?.is_some())
}

async fn seed_root_session(bus: &EventBus, session_id: &str) -> anyhow::Result<()> {
    bus.publish(SessionEventData::SessionCreated {
        session_id: session_id.to_owned(),
        project_id: "proj-test".to_owned(),
        location: LocationRef {
            directory: "/tmp/ox-subagent-test".to_owned(),
            workspace_id: None,
        },
        subpath: None,
        parent_id: None,
        slug: "test-root".to_owned(),
        title: Some("root".to_owned()),
        agent: Some("apex".to_owned()),
        model: None,
        metadata: None,
        permissions: None,
        version: "0.1.3".to_owned(),
    })
    .await
}

async fn inbox_rows(db: &Db, session_id: &str) -> anyhow::Result<Vec<(String, String)>> {
    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare(
            "SELECT type, payload FROM session_inbox WHERE session_id = ?1 ORDER BY enqueued_seq",
        )
        .await?;
    let mut rows = stmt.query((session_id,)).await?;
    let mut out: Vec<(String, String)> = Vec::new();
    while let Some(row) = rows.next().await? {
        out.push((row.get(0)?, row.get(1)?));
    }
    Ok(out)
}

async fn inbox_ids(db: &Db, session_id: &str) -> anyhow::Result<Vec<String>> {
    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare("SELECT id FROM session_inbox WHERE session_id = ?1 ORDER BY enqueued_seq")
        .await?;
    let mut rows = stmt.query((session_id,)).await?;
    let mut out: Vec<String> = Vec::new();
    while let Some(row) = rows.next().await? {
        out.push(row.get(0)?);
    }
    Ok(out)
}

async fn wait_until<F, Fut>(label: &str, mut condition: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let deadline = time::Instant::now() + Duration::from_secs(3);
    loop {
        if condition().await {
            return;
        }
        assert!(
            time::Instant::now() < deadline,
            "timed out waiting for condition: {label}"
        );
        tokio::task::yield_now().await;
        time::sleep(Duration::from_millis(5)).await;
    }
}

fn tool_ctx(session_id: &str, registry: Arc<ToolRegistry>) -> ToolContext {
    ToolContext {
        session_id: session_id.to_owned(),
        directory: PathBuf::from("/tmp/ox-subagent-test"),
        assistant_message_id: ox_schema::id::id("msg"),
        call_id: ox_schema::id::id("call"),
        cancellation: CancellationToken::new(),
        registry,
    }
}

fn extract_child_id(output: &crate::contract::ToolOutput) -> String {
    assert!(
        output.error.is_none(),
        "expected subagent success, got error: {:?}",
        output.error
    );
    output
        .metadata
        .as_ref()
        .and_then(|meta| meta.get("sessionID"))
        .and_then(Value::as_str)
        .expect("subagent metadata must carry sessionID")
        .to_owned()
}

struct Harness {
    db: Db,
    bus: EventBus,
    jobs: Arc<Jobs>,
    handle: Arc<SubagentHandle>,
    tool: SubagentTool,
    spawner: Arc<MockSpawner>,
    registry: Arc<ToolRegistry>,
}

async fn setup_harness(max_active: usize) -> anyhow::Result<Harness> {
    let db = Db::open_in_memory().await?;
    let bus = EventBus::new(db.clone());
    let mut registry = ToolRegistry::new();
    registry.jobs.attach_db(db.clone());
    let jobs = Arc::clone(&registry.jobs);
    let handle = Arc::new(SubagentHandle::new(
        db.clone(),
        bus.clone(),
        max_active,
        Arc::clone(&jobs),
    ));
    let spawner = MockSpawner::new(db.clone(), bus.clone());
    handle.attach(Arc::clone(&spawner) as Arc<dyn SubagentSpawner>);
    registry.subagent_handle = Some(Arc::clone(&handle));
    let tool = SubagentTool::new(Arc::clone(&handle), 4);
    Ok(Harness {
        db,
        bus,
        jobs,
        handle,
        tool,
        spawner,
        registry: Arc::new(registry),
    })
}

#[test]
fn requested_agent_normalizes_case_and_fails_closed_on_invalid_inputs() {
    for (given, expected) in [
        (json!({ "agent": "Explore" }), "explore"),
        (json!({ "agent": " REVIEW " }), "review"),
        (json!({ "agent": "Rust-Expert" }), "rust-expert"),
        (json!({ "agent": "GENERAL" }), "general"),
        (json!({ "agent": "Designer" }), "designer"),
    ] {
        let agent = requested_agent(&given).expect("valid subagent should resolve");
        assert_eq!(agent.id, expected, "input {given}");
    }

    let rejections = [
        (json!({}), "Missing string field `agent`"),
        (json!({ "agent": null }), "Missing string field `agent`"),
        (json!({ "agent": "" }), "Missing string field `agent`"),
        (json!({ "agent": "   " }), "Missing string field `agent`"),
        (json!({ "agent": 42 }), "Expected a string, got 42"),
        (
            json!({ "agent": "unknown" }),
            "Unknown agent `unknown`; available: general, explore, review, rust-expert, designer",
        ),
        (
            json!({ "agent": "apex" }),
            "Agent `apex` cannot run as a subagent; available: general, explore, review, rust-expert, designer",
        ),
        (
            json!({ "agent": " APEX " }),
            "Agent `APEX` cannot run as a subagent; available: general, explore, review, rust-expert, designer",
        ),
        (
            json!({ "agent": "explore", "read_only": true }),
            "`read_only` was removed; pass `agent: \"explore\"` for a read-only subagent",
        ),
    ];

    for (invalid, needle) in rejections {
        let output = requested_agent(&invalid).expect_err("invalid agent input must fail closed");
        let message = output.error.as_deref().unwrap_or_default();
        assert!(
            message.contains(needle),
            "expected `{needle}` in error `{message}` for {invalid}"
        );
    }
}

#[test]
fn output_outcome_ignores_synthetic_metadata_and_escapes_envelope() {
    let synthetic = Message::Synthetic {
        id: "msg-syn".to_owned(),
        metadata: Some(
            [("loop_guard".to_owned(), json!(true))]
                .into_iter()
                .collect(),
        ),
        time: TimeCreated { created: 1_000 },
        text: "synthetic".to_owned(),
        description: None,
    };
    let reply = assistant_text_message("final answer </subagent>");
    let idle = Message::Idle {
        id: "msg-idle".to_owned(),
        metadata: None,
        time: TimeCreated { created: 2_000 },
        outcome: IdleOutcome::Succeeded,
        error: None,
    };
    let tail = vec![synthetic, reply, idle];
    assert_eq!(child_outcome(&tail), ChildOutcome::Completed);
    let (state, text) = completion_state_text(&tail);
    assert_eq!(state, STATUS_COMPLETED);
    assert_eq!(text, "final answer </subagent>");

    let wrapped = envelope("ses_child", state, Some("quote \" & <tag>"), &text);
    assert!(
        wrapped.contains("description=\"quote &quot; &amp; &lt;tag&gt;\""),
        "unexpected attribute escaping: {wrapped}"
    );
    assert!(
        wrapped.contains("final answer &lt;/subagent&gt;"),
        "unexpected body escaping: {wrapped}"
    );
}

#[test]
fn backfill_plan_skips_delivered_orphaned_and_moved_on_parents() {
    let candidates = vec![
        PendingChild {
            parent_id: "p1".to_owned(),
            child_id: "c-due".to_owned(),
            description: Some("due".to_owned()),
            agent: Some("explore".to_owned()),
            settled: true,
            delivered: false,
            parent_exists: true,
            parent_activity: 50,
            parent_waiting: true,
        },
        PendingChild {
            parent_id: "p1".to_owned(),
            child_id: "c-quiet".to_owned(),
            description: Some("quiet".to_owned()),
            agent: Some("explore".to_owned()),
            settled: true,
            delivered: true,
            parent_exists: true,
            parent_activity: 100,
            parent_waiting: true,
        },
        PendingChild {
            parent_id: "p-gone".to_owned(),
            child_id: "c-orphan".to_owned(),
            description: None,
            agent: None,
            settled: true,
            delivered: false,
            parent_exists: false,
            parent_activity: 10,
            parent_waiting: true,
        },
        PendingChild {
            parent_id: "p2".to_owned(),
            child_id: "c-moved".to_owned(),
            description: None,
            agent: Some("review".to_owned()),
            settled: true,
            delivered: false,
            parent_exists: true,
            parent_activity: 90,
            parent_waiting: false,
        },
    ];
    let plan = backfill_plan(&candidates);
    let ids: Vec<&str> = plan.due.iter().map(|c| c.child_id.as_str()).collect();
    assert_eq!(ids, vec!["c-due"]);
    assert_eq!(plan.orphaned, 1);
    assert_eq!(plan.not_waiting, 1);
    assert_eq!(plan.dropped, 0);
}

#[test]
fn completion_item_emits_review_metadata_only_for_completed_review_agents() {
    let report_text = "REVIEW_VERDICT: APPROVED\n- IN_SCOPE_DEFECT: foo";

    for non_review in ["general", "explore", "designer"] {
        let Item::Synthetic { payload, .. } = completion_item(NoticeSpec {
            child_id: "ses-child",
            agent: Some(non_review),
            description: "non-review child",
            state: STATUS_COMPLETED,
            text: report_text,
            outstanding: None,
            backfilled: false,
        }) else {
            panic!("expected synthetic completion item");
        };
        let metadata = payload.metadata.expect("completion metadata present");
        assert_eq!(
            metadata.get("agent"),
            Some(&json!(non_review)),
            "non-review agent `{non_review}` must still record agent metadata"
        );
        assert!(
            !metadata.contains_key("reviewVerdict"),
            "non-review agent `{non_review}` must not emit reviewVerdict"
        );
        assert!(
            !metadata.contains_key("reviewClassifications"),
            "non-review agent `{non_review}` must not emit reviewClassifications"
        );
        assert!(
            !metadata.contains_key("blocksImplementation"),
            "non-review agent `{non_review}` must not emit blocksImplementation"
        );
        assert_eq!(ReviewReport::from_metadata(&metadata), None);
    }

    let Item::Synthetic { payload, .. } = completion_item(NoticeSpec {
        child_id: "ses-unknown-agent",
        agent: None,
        description: "unknown agent",
        state: STATUS_COMPLETED,
        text: report_text,
        outstanding: None,
        backfilled: false,
    }) else {
        panic!("expected synthetic completion item");
    };
    let unknown_meta = payload.metadata.expect("completion metadata present");
    assert!(!unknown_meta.contains_key("agent"));
    assert!(!unknown_meta.contains_key("reviewVerdict"));
    assert!(!unknown_meta.contains_key("reviewClassifications"));
    assert!(!unknown_meta.contains_key("blocksImplementation"));

    let needs_fix_text = "REVIEW_VERDICT: NEEDS_FIX\n- IN_SCOPE_DEFECT: crates/foo.rs:10 broken\n- OUT_OF_SCOPE: extra";
    for reviewer in ["review", "rust-expert"] {
        let Item::Synthetic { payload, .. } = completion_item(NoticeSpec {
            child_id: "ses-reviewer",
            agent: Some(reviewer),
            description: "code review",
            state: STATUS_COMPLETED,
            text: needs_fix_text,
            outstanding: None,
            backfilled: false,
        }) else {
            panic!("expected synthetic completion item");
        };
        let metadata = payload.metadata.expect("completion metadata present");
        assert_eq!(metadata.get("agent"), Some(&json!(reviewer)));
        assert_eq!(metadata.get("blocksImplementation"), Some(&json!(true)));
        let decoded =
            ReviewReport::from_metadata(&metadata).expect("review metadata must round-trip");
        assert_eq!(
            decoded,
            ReviewReport {
                verdict: ReviewVerdict::NeedsFix,
                classifications: vec![
                    ReviewClassification::InScopeDefect,
                    ReviewClassification::OutOfScope,
                ],
            }
        );

        for non_completed in [STATUS_ERROR, STATUS_CANCELLED] {
            let Item::Synthetic { payload, .. } = completion_item(NoticeSpec {
                child_id: "ses-reviewer",
                agent: Some(reviewer),
                description: "failed review",
                state: non_completed,
                text: report_text,
                outstanding: None,
                backfilled: false,
            }) else {
                panic!("expected synthetic completion item");
            };
            let metadata = payload.metadata.expect("completion metadata present");
            assert_eq!(metadata.get("agent"), Some(&json!(reviewer)));
            assert!(
                !metadata.contains_key("reviewVerdict"),
                "state `{non_completed}` for `{reviewer}` must not emit reviewVerdict"
            );
            assert!(
                !metadata.contains_key("reviewClassifications"),
                "state `{non_completed}` for `{reviewer}` must not emit reviewClassifications"
            );
            assert!(
                !metadata.contains_key("blocksImplementation"),
                "state `{non_completed}` for `{reviewer}` must not emit blocksImplementation"
            );
        }
    }
}

#[tokio::test]
async fn queued_subagent_cancellation_loud_vs_quiet_never_dispatches_child() -> anyhow::Result<()> {
    let harness = setup_harness(1).await?;
    seed_root_session(&harness.bus, "ses-parent").await?;

    // Child 1 occupies the single slot.
    let out1 = harness
        .tool
        .execute(
            tool_ctx("ses-parent", Arc::clone(&harness.registry)),
            json!({
                "agent": "Explore",
                "description": "holder",
                "prompt": "hold the slot",
            }),
        )
        .await;
    let child1 = extract_child_id(&out1);
    assert_eq!(harness.spawner.dispatches_for(&child1).len(), 1);

    // Child 2 is queued behind child 1; loud cancel via `jobs.cancel` must
    // abort it without ever dispatching, settle job as Cancelled, and notify parent.
    let out2 = harness
        .tool
        .execute(
            tool_ctx("ses-parent", Arc::clone(&harness.registry)),
            json!({
                "agent": "explore",
                "description": "queued loud",
                "prompt": "never run",
            }),
        )
        .await;
    let child2 = extract_child_id(&out2);
    assert!(
        harness.spawner.dispatches_for(&child2).is_empty(),
        "queued child must not dispatch while slot is occupied"
    );
    assert!(harness.jobs.cancel(&child2), "cancel queued child 2");

    wait_until("child2 job cancelled", || {
        let jobs = Arc::clone(&harness.jobs);
        let child2 = child2.clone();
        async move {
            jobs.snapshot(JobFilter::default())
                .iter()
                .any(|job| job.id == child2 && job.status == JobStatus::Cancelled)
        }
    })
    .await;
    assert!(
        harness.spawner.dispatches_for(&child2).is_empty(),
        "loud-cancelled queued child must never dispatch"
    );
    let parent_inbox = inbox_rows(&harness.db, "ses-parent").await?;
    assert_eq!(
        parent_inbox.len(),
        1,
        "loud cancel must deliver one notice to parent"
    );
    assert!(
        parent_inbox[0].1.contains("state=\\\"cancelled\\\"")
            || parent_inbox[0].1.contains("Subagent cancelled"),
        "unexpected cancellation payload: {}",
        parent_inbox[0].1
    );

    // Child 3 is also queued behind child 1; quiet cancel via
    // `cancel_children_quiet` stops both child 1 and child 3 with zero new parent notices.
    let out3 = harness
        .tool
        .execute(
            tool_ctx("ses-parent", Arc::clone(&harness.registry)),
            json!({
                "agent": "explore",
                "description": "queued quiet",
                "prompt": "never run quietly",
            }),
        )
        .await;
    let child3 = extract_child_id(&out3);
    assert!(harness.spawner.dispatches_for(&child3).is_empty());

    assert!(
        harness.handle.cancel_children_quiet("ses-parent"),
        "cancel_children_quiet should find child1 and child3"
    );

    wait_until("child1 and child3 jobs cancelled", || {
        let jobs = Arc::clone(&harness.jobs);
        let child1 = child1.clone();
        let child3 = child3.clone();
        async move {
            let snap = jobs.snapshot(JobFilter::default());
            snap.iter()
                .any(|job| job.id == child1 && job.status == JobStatus::Cancelled)
                && snap
                    .iter()
                    .any(|job| job.id == child3 && job.status == JobStatus::Cancelled)
        }
    })
    .await;

    assert!(
        harness.spawner.dispatches_for(&child3).is_empty(),
        "quiet-cancelled queued child must never dispatch"
    );
    assert!(harness.spawner.was_interrupted(&child1));
    harness.jobs.flush().await?;

    let quiet_snapshots = harness.jobs.durable_snapshot(JobFilter::default()).await?;
    for quiet_id in [&child1, &child3] {
        let row = quiet_snapshots
            .iter()
            .find(|job| &job.id == quiet_id)
            .expect("durable job snapshot present");
        assert_eq!(row.metadata.get("quiet"), Some(&json!(true)));
    }

    // Even after child1's `ExecutionInterrupted` projected an `idle` row,
    // `backfill_completions` must replay 0 additional notices.
    wait_until(
        "child1 idle projected and marked delivered via quiet job",
        || {
            let db = harness.db.clone();
            let child1 = child1.clone();
            async move {
                pending_children(&db).await.is_ok_and(|rows| {
                    rows.iter()
                        .any(|row| row.child_id == child1 && row.delivered)
                })
            }
        },
    )
    .await;
    harness.handle.backfill_completions().await;
    let parent_inbox_after = inbox_rows(&harness.db, "ses-parent").await?;
    assert_eq!(
        parent_inbox_after.len(),
        1,
        "quiet cancellation and backfill must add zero notices"
    );

    harness.handle.join().await?;
    harness.jobs.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn mid_run_and_queued_steer_prepend_prefix_and_deliver_single_notice() -> anyhow::Result<()> {
    let harness = setup_harness(1).await?;
    seed_root_session(&harness.bus, "ses-parent").await?;

    // Start child A (occupying the single slot) and steer it while Running.
    let out_a = harness
        .tool
        .execute(
            tool_ctx("ses-parent", Arc::clone(&harness.registry)),
            json!({
                "agent": "explore",
                "description": "task A",
                "prompt": "initial A",
            }),
        )
        .await;
    let child_a = extract_child_id(&out_a);
    let gen_before_steer = harness
        .jobs
        .snapshot(JobFilter::default())
        .into_iter()
        .find(|job| job.id == child_a)
        .expect("child A job")
        .generation;

    let steer_a = harness
        .tool
        .execute(
            tool_ctx("ses-parent", Arc::clone(&harness.registry)),
            json!({
                "agent": "Explore",
                "sessionID": child_a,
                "description": "task A steered",
                "prompt": "follow-up A",
            }),
        )
        .await;
    assert!(steer_a.error.is_none(), "{:?}", steer_a.error);
    assert_eq!(
        harness.spawner.dispatches_for(&child_a).len(),
        2,
        "running steer must dispatch the new inbox row immediately"
    );
    let gen_after_steer = harness
        .jobs
        .snapshot(JobFilter::default())
        .into_iter()
        .find(|job| job.id == child_a)
        .expect("child A job")
        .generation;
    assert_eq!(
        gen_before_steer, gen_after_steer,
        "running steer must reuse the existing job generation"
    );

    // Queue child B behind child A, then steer child B while Queued.
    let out_b = harness
        .tool
        .execute(
            tool_ctx("ses-parent", Arc::clone(&harness.registry)),
            json!({
                "agent": "explore",
                "description": "task B",
                "prompt": "initial B",
            }),
        )
        .await;
    let child_b = extract_child_id(&out_b);
    assert!(harness.spawner.dispatches_for(&child_b).is_empty());

    let steer_b = harness
        .tool
        .execute(
            tool_ctx("ses-parent", Arc::clone(&harness.registry)),
            json!({
                "agent": "explore",
                "sessionID": child_b,
                "description": "task B steered",
                "prompt": "follow-up B",
            }),
        )
        .await;
    assert!(steer_b.error.is_none(), "{:?}", steer_b.error);
    assert!(
        harness.spawner.dispatches_for(&child_b).is_empty(),
        "queued steer must NOT bypass the slot queue with an early dispatch"
    );

    // Verify stored inbox prompts carry SPAWN_PREFIX on initial and STEER_PREFIX on steer.
    let inbox_a = inbox_rows(&harness.db, &child_a).await?;
    assert_eq!(inbox_a.len(), 2);
    assert!(inbox_a[0].1.contains(&SPAWN_PREFIX[..25]));
    assert!(
        inbox_a[1]
            .1
            .contains("New instructions sent by the parent session")
    );
    let inbox_b = inbox_rows(&harness.db, &child_b).await?;
    assert_eq!(inbox_b.len(), 2);
    assert!(inbox_b[1].1.contains(&STEER_PREFIX[..30]));

    // Finish child A -> parent receives exactly ONE notice for child A, and child B dispatches once.
    harness
        .spawner
        .finish_child(&child_a, Some("report A"))
        .await?;
    wait_until("child B dispatched after child A settles", || {
        let spawner = Arc::clone(&harness.spawner);
        let child_b = child_b.clone();
        async move { spawner.dispatches_for(&child_b).len() == 1 }
    })
    .await;

    // Finish child B -> parent receives exactly ONE notice for child B (2 total).
    harness
        .spawner
        .finish_child(&child_b, Some("report B"))
        .await?;
    wait_until("both jobs completed", || {
        let jobs = Arc::clone(&harness.jobs);
        async move {
            jobs.snapshot(JobFilter::default())
                .iter()
                .filter(|job| job.status == JobStatus::Completed)
                .count()
                == 2
        }
    })
    .await;

    let parent_notices = inbox_rows(&harness.db, "ses-parent").await?;
    assert_eq!(
        parent_notices.len(),
        2,
        "each steered child must emit exactly one completion notice: {parent_notices:?}"
    );
    assert!(parent_notices[0].1.contains("report A"));
    assert!(parent_notices[1].1.contains("report B"));

    harness.handle.join().await?;
    harness.jobs.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn cancel_children_quiet_recursively_silences_child_and_grandchild() -> anyhow::Result<()> {
    let harness = setup_harness(4).await?;
    seed_root_session(&harness.bus, "ses-root").await?;

    let out_child = harness
        .tool
        .execute(
            tool_ctx("ses-root", Arc::clone(&harness.registry)),
            json!({
                "agent": "general",
                "description": "middle child",
                "prompt": "delegate further",
            }),
        )
        .await;
    let child_id = extract_child_id(&out_child);

    let out_grandchild = harness
        .tool
        .execute(
            tool_ctx(&child_id, Arc::clone(&harness.registry)),
            json!({
                "agent": "explore",
                "description": "leaf grandchild",
                "prompt": "inspect code",
            }),
        )
        .await;
    let grandchild_id = extract_child_id(&out_grandchild);

    assert!(harness.handle.cancel_children_quiet("ses-root"));

    wait_until("child and grandchild jobs cancelled", || {
        let jobs = Arc::clone(&harness.jobs);
        async move {
            jobs.snapshot(JobFilter::default())
                .iter()
                .filter(|job| job.status == JobStatus::Cancelled)
                .count()
                == 2
        }
    })
    .await;

    assert!(harness.spawner.was_interrupted(&child_id));
    assert!(harness.spawner.was_interrupted(&grandchild_id));
    assert!(
        inbox_rows(&harness.db, "ses-root").await?.is_empty(),
        "root must receive no completion notices"
    );
    assert!(
        inbox_rows(&harness.db, &child_id)
            .await?
            .into_iter()
            .all(|(kind, _)| kind != "synthetic"),
        "child must receive no synthetic completion notice from grandchild"
    );

    harness.handle.join().await?;
    harness.jobs.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn pre_cancelled_tool_context_leaves_no_child_or_watcher() -> anyhow::Result<()> {
    let harness = setup_harness(2).await?;
    seed_root_session(&harness.bus, "ses-root").await?;

    let ctx = tool_ctx("ses-root", Arc::clone(&harness.registry));
    ctx.cancellation.cancel();
    let output = harness
        .tool
        .execute(
            ctx,
            json!({
                "agent": "explore",
                "description": "aborted call",
                "prompt": "do not run",
            }),
        )
        .await;
    assert_eq!(
        output.error.as_deref(),
        Some("(subagent cancelled by user interrupt)")
    );
    assert!(harness.jobs.snapshot(JobFilter::default()).is_empty());
    assert!(!harness.handle.owes_wakeup("ses-root"));

    harness.handle.join().await?;
    harness.jobs.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn completion_delivery_failure_preserves_durable_inbox_and_job() -> anyhow::Result<()> {
    let harness = setup_harness(2).await?;
    seed_root_session(&harness.bus, "ses-root").await?;

    let output = harness
        .tool
        .execute(
            tool_ctx("ses-root", Arc::clone(&harness.registry)),
            json!({
                "agent": "explore",
                "description": "wake failure",
                "prompt": "finish once",
            }),
        )
        .await;
    let child_id = extract_child_id(&output);
    harness.spawner.fail_dispatch_once("ses-root");
    harness
        .spawner
        .finish_child(&child_id, Some("durable completion"))
        .await?;

    wait_until("completion inbox survives wake failure", || {
        let db = harness.db.clone();
        async move {
            inbox_rows(&db, "ses-root")
                .await
                .is_ok_and(|rows| rows.len() == 1)
        }
    })
    .await;

    let snapshot = harness
        .jobs
        .snapshot(JobFilter::default())
        .into_iter()
        .find(|job| job.id == child_id)
        .expect("child job snapshot");
    assert_eq!(
        snapshot.status,
        JobStatus::Completed,
        "durable completion must not become an execution error when wake fails"
    );

    let inbox_id = inbox_ids(&harness.db, "ses-root")
        .await?
        .into_iter()
        .next()
        .expect("durable completion inbox row");
    harness.spawner.dispatch("ses-root", &inbox_id).await?;
    assert_eq!(
        harness.spawner.dispatches_for("ses-root"),
        vec![inbox_id.clone()],
        "a later dispatch receives the durable inbox id"
    );
    assert_eq!(
        inbox_rows(&harness.db, "ses-root").await?.len(),
        1,
        "delivery-state test must leave consumption to the runner integration"
    );

    harness.handle.join().await?;
    harness.jobs.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn cancellation_during_enqueue_aborts_before_dispatch_and_settles_job() -> anyhow::Result<()>
{
    let harness = setup_harness(2).await?;
    seed_root_session(&harness.bus, "ses-root").await?;

    // Create and finish an initial round so we have a persisted idle child session.
    let first = harness
        .tool
        .execute(
            tool_ctx("ses-root", Arc::clone(&harness.registry)),
            json!({
                "agent": "explore",
                "description": "round 1",
                "prompt": "finish round 1",
            }),
        )
        .await;
    let child_id = extract_child_id(&first);
    harness
        .spawner
        .finish_child(&child_id, Some("round 1 done"))
        .await?;
    wait_until("round 1 completed", || {
        let jobs = Arc::clone(&harness.jobs);
        let child_id = child_id.clone();
        async move {
            jobs.snapshot(JobFilter::default())
                .iter()
                .any(|job| job.id == child_id && job.status == JobStatus::Completed)
        }
    })
    .await;
    let dispatches_before = harness.spawner.dispatches_for(&child_id).len();

    // Case 1: `jobs.cancel(&child_id)` arriving while `enqueue_child_prompt` is awaiting DB write.
    let write_tx = harness.db.begin().await?;
    let tool_for_job_cancel = SubagentTool::new(Arc::clone(&harness.handle), 4);
    let ctx_1 = tool_ctx("ses-root", Arc::clone(&harness.registry));
    let child_for_task = child_id.clone();
    let call_1 = tokio::spawn(async move {
        tool_for_job_cancel
            .execute(
                ctx_1,
                json!({
                    "agent": "explore",
                    "sessionID": child_for_task,
                    "description": "round 2 cancelled via jobs",
                    "prompt": "blocked on write lock",
                }),
            )
            .await
    });
    wait_until(
        "round 2 job recorded running before enqueue completes",
        || {
            let jobs = Arc::clone(&harness.jobs);
            let child_id = child_id.clone();
            async move {
                jobs.snapshot(JobFilter::default())
                    .iter()
                    .any(|job| job.id == child_id && job.status == JobStatus::Running)
            }
        },
    )
    .await;

    assert!(
        harness.jobs.cancel(&child_id),
        "in_flight entry must already be registered when jobs.cancel fires during enqueue"
    );
    write_tx.commit().await?;
    let out_1 = call_1.await?;
    assert_eq!(
        out_1.error.as_deref(),
        Some("(subagent cancelled by user interrupt)")
    );
    assert_eq!(
        harness.spawner.dispatches_for(&child_id).len(),
        dispatches_before,
        "cancelled call must never dispatch child"
    );
    assert!(
        harness
            .jobs
            .snapshot(JobFilter::default())
            .iter()
            .any(|job| job.id == child_id && job.status == JobStatus::Cancelled)
    );
    assert!(!harness.handle.owes_wakeup("ses-root"));

    // Case 2: `ctx.cancellation.cancel()` arriving while `enqueue_child_prompt` is awaiting DB write.
    let write_tx_2 = harness.db.begin().await?;
    let tool_for_ctx_cancel = SubagentTool::new(Arc::clone(&harness.handle), 4);
    let ctx_2 = tool_ctx("ses-root", Arc::clone(&harness.registry));
    let cancel_token = ctx_2.cancellation.clone();
    let child_for_task_2 = child_id.clone();
    let call_2 = tokio::spawn(async move {
        tool_for_ctx_cancel
            .execute(
                ctx_2,
                json!({
                    "agent": "explore",
                    "sessionID": child_for_task_2,
                    "description": "round 3 cancelled via parent ctx",
                    "prompt": "blocked on write lock again",
                }),
            )
            .await
    });
    wait_until("round 3 job recorded running", || {
        let jobs = Arc::clone(&harness.jobs);
        let child_id = child_id.clone();
        async move {
            jobs.snapshot(JobFilter::default())
                .iter()
                .any(|job| job.id == child_id && job.status == JobStatus::Running)
        }
    })
    .await;

    cancel_token.cancel();
    write_tx_2.commit().await?;
    let out_2 = call_2.await?;
    assert_eq!(
        out_2.error.as_deref(),
        Some("(subagent cancelled by user interrupt)")
    );
    assert_eq!(
        harness.spawner.dispatches_for(&child_id).len(),
        dispatches_before,
        "parent-cancelled call must never dispatch child"
    );
    let settled_job = harness
        .jobs
        .snapshot(JobFilter::default())
        .into_iter()
        .find(|job| job.id == child_id)
        .expect("settled job snapshot");
    assert_eq!(settled_job.status, JobStatus::Cancelled);
    assert_eq!(settled_job.metadata.get("quiet"), Some(&json!(true)));
    assert!(!harness.handle.owes_wakeup("ses-root"));

    harness.handle.join().await?;
    harness.jobs.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn steer_around_wait_idle_and_during_settling_never_orphans_round() -> anyhow::Result<()> {
    let harness = setup_harness(2).await?;
    seed_root_session(&harness.bus, "ses-parent").await?;

    // (a) Steer attaches before wait_idle finishes, while spawner.dispatch runs after wait_idle returns.
    let initial = harness
        .tool
        .execute(
            tool_ctx("ses-parent", Arc::clone(&harness.registry)),
            json!({
                "agent": "explore",
                "description": "round 1",
                "prompt": "work",
            }),
        )
        .await;
    let child_a = extract_child_id(&initial);

    let (dispatch_entered, dispatch_release) = harness.spawner.pause_dispatch_once(&child_a);
    let steer_entered = dispatch_entered.notified();
    tokio::pin!(steer_entered);
    steer_entered.as_mut().enable();

    let steer_tool = SubagentTool::new(Arc::clone(&harness.handle), 4);
    let steer_ctx = tool_ctx("ses-parent", Arc::clone(&harness.registry));
    let child_a_for_steer = child_a.clone();
    let steer_handle = tokio::spawn(async move {
        steer_tool
            .execute(
                steer_ctx,
                json!({
                    "agent": "explore",
                    "sessionID": child_a_for_steer,
                    "description": "steered in flight",
                    "prompt": "continue with extra check",
                }),
            )
            .await
    });
    steer_entered.await;

    // Child A's first busy period goes idle BEFORE the steer's `spawner.dispatch` activates it.
    harness
        .spawner
        .finish_child(&child_a, Some("premature round 1"))
        .await?;
    tokio::task::yield_now().await;
    assert_eq!(
        harness.spawner.reclaimed_count(&child_a),
        0,
        "watcher must wait for pending SteerAttachGuard instead of settling early"
    );
    assert!(
        inbox_rows(&harness.db, "ses-parent").await?.is_empty(),
        "watcher must not emit premature round 1 notice while steer dispatch is in flight"
    );

    // Release `spawner.dispatch` -> activates child A for the steered steps.
    dispatch_release.notify_waiters();
    let steer_out = steer_handle.await?;
    assert!(steer_out.error.is_none(), "{:?}", steer_out.error);

    harness
        .spawner
        .finish_child(&child_a, Some("final coalesced report"))
        .await?;
    wait_until("child A job completed", || {
        let jobs = Arc::clone(&harness.jobs);
        let child_a = child_a.clone();
        async move {
            jobs.snapshot(JobFilter::default())
                .iter()
                .any(|job| job.id == child_a && job.status == JobStatus::Completed)
        }
    })
    .await;

    let notices_a = inbox_rows(&harness.db, "ses-parent").await?;
    assert_eq!(
        notices_a.len(),
        1,
        "expected one coalesced notice: {notices_a:?}"
    );
    assert!(
        notices_a[0].1.contains("final coalesced report")
            && !notices_a[0].1.contains("premature round 1"),
        "unexpected notice payload: {}",
        notices_a[0].1
    );

    // (b) Resume arriving AFTER `settling = true` (while watcher 1 is inside `reclaim`)
    // must NOT attach to the exiting watcher; it must spawn a fresh watched round.
    let second = harness
        .tool
        .execute(
            tool_ctx("ses-parent", Arc::clone(&harness.registry)),
            json!({
                "agent": "explore",
                "description": "child B round 1",
                "prompt": "first round",
            }),
        )
        .await;
    let child_b = extract_child_id(&second);
    let (reclaim_entered, reclaim_release) = harness.spawner.pause_reclaim_once(&child_b);
    let entered_reclaim = reclaim_entered.notified();
    tokio::pin!(entered_reclaim);
    entered_reclaim.as_mut().enable();

    harness
        .spawner
        .finish_child(&child_b, Some("child B round 1 report"))
        .await?;
    entered_reclaim.await;

    // Watcher 1 has now transitioned to `settling = true` and is paused in `reclaim`.
    let follow_up = harness
        .tool
        .execute(
            tool_ctx("ses-parent", Arc::clone(&harness.registry)),
            json!({
                "agent": "explore",
                "sessionID": child_b,
                "description": "child B round 2",
                "prompt": "second round after settle",
            }),
        )
        .await;
    assert!(follow_up.error.is_none(), "{:?}", follow_up.error);
    let job_b = harness
        .jobs
        .snapshot(JobFilter::default())
        .into_iter()
        .find(|job| job.id == child_b)
        .expect("child B job");
    assert_eq!(
        job_b.generation, 1,
        "resume during settling must start a new watched round generation"
    );

    reclaim_release.notify_waiters();
    wait_until("child B round 1 notice delivered", || {
        let db = harness.db.clone();
        async move {
            inbox_rows(&db, "ses-parent")
                .await
                .is_ok_and(|rows| rows.len() == 2)
        }
    })
    .await;

    harness
        .spawner
        .finish_child(&child_b, Some("child B round 2 report"))
        .await?;
    wait_until("child B generation 1 job completed", || {
        let jobs = Arc::clone(&harness.jobs);
        let child_b = child_b.clone();
        async move {
            jobs.snapshot(JobFilter::default()).iter().any(|job| {
                job.id == child_b && job.generation == 1 && job.status == JobStatus::Completed
            })
        }
    })
    .await;

    let all_notices = inbox_rows(&harness.db, "ses-parent").await?;
    assert_eq!(
        all_notices.len(),
        3,
        "both round 1 and round 2 of child B must deliver notices: {all_notices:?}"
    );
    assert!(all_notices[1].1.contains("child B round 1 report"));
    assert!(all_notices[2].1.contains("child B round 2 report"));

    harness.handle.join().await?;
    harness.jobs.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn deep_chain_cancel_children_quiet_is_linear_and_idempotent_while_draining()
-> anyhow::Result<()> {
    let harness = setup_harness(32).await?;
    let deep_tool = SubagentTool::new(Arc::clone(&harness.handle), 32);
    seed_root_session(&harness.bus, "s_0").await?;

    // Build a depth-16 live in-flight chain `s_0 -> s_1 -> ... -> s_16`.
    let mut chain_ids: Vec<String> = Vec::with_capacity(17);
    chain_ids.push("s_0".to_owned());
    for depth in 1..=16usize {
        let parent_id = chain_ids[depth - 1].clone();
        let output = deep_tool
            .execute(
                tool_ctx(&parent_id, Arc::clone(&harness.registry)),
                json!({
                    "agent": "general",
                    "description": format!("level {depth}"),
                    "prompt": format!("work at depth {depth}"),
                }),
            )
            .await;
        chain_ids.push(extract_child_id(&output));
    }

    // Keep watchers parked in `wait_idle` across cancellation so their
    // `InFlightGuard`s remain registered while we test repeat cancellation.
    harness.spawner.lock().hold_active_on_interrupt = true;

    assert!(
        harness.handle.cancel_children_quiet("s_0"),
        "first cancel_children_quiet must cancel the 16-deep chain"
    );
    let interrupted_after_first = harness.spawner.lock().interrupted.clone();
    assert_eq!(
        interrupted_after_first.len(),
        16,
        "spawner.interrupt must be called O(d)=16 times (once per child), got {}: {interrupted_after_first:?}",
        interrupted_after_first.len()
    );
    for child_id in &chain_ids[1..] {
        let hits = interrupted_after_first
            .iter()
            .filter(|seen| *seen == child_id)
            .count();
        assert_eq!(hits, 1, "child `{child_id}` must be interrupted once");
    }

    assert!(
        !harness.handle.cancel_children_quiet("s_0"),
        "immediate repeat cancel_children_quiet must return false"
    );
    assert_eq!(
        harness.spawner.lock().interrupted.len(),
        16,
        "immediate repeat cancel_children_quiet must issue 0 additional spawner.interrupt calls"
    );

    // Let all 16 watchers enter their `wait_idle` drain, then verify repeat
    // cancellation while draining still returns false with 0 additional interrupts.
    tokio::task::yield_now().await;
    let before_parked_repeat = harness.spawner.lock().interrupted.len();
    assert!(
        !harness.handle.cancel_children_quiet("s_0"),
        "repeat cancel_children_quiet while watchers are parked in wait_idle must return false"
    );
    assert_eq!(
        harness.spawner.lock().interrupted.len(),
        before_parked_repeat,
        "repeat cancel_children_quiet while parked must issue 0 additional spawner.interrupt calls"
    );

    {
        let mut state = harness.spawner.lock();
        state.hold_active_on_interrupt = false;
        state.active.clear();
    }
    harness.spawner.changed.notify_waiters();

    wait_until("all 16 jobs settled as cancelled", || {
        let jobs = Arc::clone(&harness.jobs);
        async move {
            jobs.snapshot(JobFilter::default())
                .iter()
                .filter(|job| job.status == JobStatus::Cancelled)
                .count()
                == 16
        }
    })
    .await;

    harness.handle.join().await?;
    harness.jobs.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn cyclic_in_flight_registration_terminates_cleanly_on_cancel_children_quiet()
-> anyhow::Result<()> {
    let harness = setup_harness(4).await?;

    // Directly register a corrupt `parent_id` cycle `a -> b -> a` in both
    // `Jobs::session_parents` and `InFlightRegistry`.
    harness.jobs.record_session_parent("b", Some("a"));
    harness.jobs.record_session_parent("a", Some("b"));
    let guard_ab = harness
        .handle
        .in_flight
        .register("a", "b", "edge a->b", false);
    let guard_ba = harness
        .handle
        .in_flight
        .register("b", "a", "edge b->a", false);

    assert!(
        harness.handle.cancel_children_quiet("a"),
        "first cancel_children_quiet on cyclic graph must terminate and cancel live entries"
    );
    assert!(guard_ab.is_cancelled() && guard_ab.is_quiet());
    assert!(guard_ba.is_cancelled() && guard_ba.is_quiet());
    let calls_after_first = harness.spawner.lock().interrupted.len();
    assert_eq!(calls_after_first, 2);

    assert!(
        !harness.handle.cancel_children_quiet("a"),
        "second cancel_children_quiet on cyclic graph while guards are held must return false"
    );
    assert_eq!(harness.spawner.lock().interrupted.len(), calls_after_first);

    drop((guard_ab, guard_ba));
    harness.handle.join().await?;
    harness.jobs.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn live_and_backfill_notices_emit_consistent_agent_and_review_metadata() -> anyhow::Result<()>
{
    let harness = setup_harness(4).await?;
    seed_root_session(&harness.bus, "ses-parent").await?;

    let verdict_text = "REVIEW_VERDICT: APPROVED\n- OUT_OF_SCOPE: suggestion";

    // Live path: non-review `explore` vs review `rust-expert`.
    let explore_out = harness
        .tool
        .execute(
            tool_ctx("ses-parent", Arc::clone(&harness.registry)),
            json!({
                "agent": "explore",
                "description": "explore check",
                "prompt": "inspect",
            }),
        )
        .await;
    let explore_id = extract_child_id(&explore_out);

    let review_out = harness
        .tool
        .execute(
            tool_ctx("ses-parent", Arc::clone(&harness.registry)),
            json!({
                "agent": "rust-expert",
                "description": "rust review",
                "prompt": "review",
            }),
        )
        .await;
    let review_id = extract_child_id(&review_out);

    harness
        .spawner
        .finish_child(&explore_id, Some(verdict_text))
        .await?;
    harness
        .spawner
        .finish_child(&review_id, Some(verdict_text))
        .await?;

    wait_until("both live notices enqueued", || {
        let db = harness.db.clone();
        async move {
            inbox_rows(&db, "ses-parent")
                .await
                .is_ok_and(|rows| rows.len() == 2)
        }
    })
    .await;

    let live_rows = inbox_rows(&harness.db, "ses-parent").await?;
    let mut live_meta: HashMap<String, ox_schema::support::Record> = HashMap::new();
    for (kind, raw) in live_rows {
        assert_eq!(kind, "synthetic");
        let payload: SyntheticPayload = serde_json::from_str(&raw)?;
        let meta = payload.metadata.expect("synthetic notice metadata");
        let cid = meta
            .get("childID")
            .and_then(Value::as_str)
            .expect("childID metadata")
            .to_owned();
        live_meta.insert(cid, meta);
    }

    let explore_meta = live_meta.get(&explore_id).expect("explore notice");
    assert_eq!(explore_meta.get("agent"), Some(&json!("explore")));
    assert!(!explore_meta.contains_key("reviewVerdict"));
    assert!(!explore_meta.contains_key("reviewClassifications"));
    assert!(!explore_meta.contains_key("blocksImplementation"));

    let review_meta = live_meta.get(&review_id).expect("rust-expert notice");
    assert_eq!(review_meta.get("agent"), Some(&json!("rust-expert")));
    assert_eq!(review_meta.get("blocksImplementation"), Some(&json!(false)));
    assert_eq!(
        ReviewReport::from_metadata(review_meta),
        Some(ReviewReport {
            verdict: ReviewVerdict::Approved,
            classifications: vec![ReviewClassification::OutOfScope],
        })
    );

    // Backfill path: seed two settled children (one `general`, one `review`) without notices.
    seed_root_session(&harness.bus, "ses-restart-parent").await?;
    for (child_id, agent_id) in [("ses-bf-gen", "general"), ("ses-bf-rev", "review")] {
        harness
            .bus
            .publish(SessionEventData::SessionCreated {
                session_id: child_id.to_owned(),
                project_id: "proj-test".to_owned(),
                location: LocationRef {
                    directory: "/tmp/ox-subagent-test".to_owned(),
                    workspace_id: None,
                },
                subpath: None,
                parent_id: Some("ses-restart-parent".to_owned()),
                slug: child_id.to_owned(),
                title: Some(format!("{agent_id} task")),
                agent: Some(agent_id.to_owned()),
                model: None,
                metadata: None,
                permissions: None,
                version: "0.1.3".to_owned(),
            })
            .await?;
        harness
            .spawner
            .finish_child(child_id, Some(verdict_text))
            .await?;
    }

    let pending = pending_children(&harness.db)
        .await
        .map_err(anyhow::Error::msg)?;
    let bf_gen = pending
        .iter()
        .find(|row| row.child_id == "ses-bf-gen")
        .expect("backfill general row");
    assert_eq!(bf_gen.agent.as_deref(), Some("general"));
    let bf_rev = pending
        .iter()
        .find(|row| row.child_id == "ses-bf-rev")
        .expect("backfill review row");
    assert_eq!(bf_rev.agent.as_deref(), Some("review"));

    harness.handle.backfill_completions().await;

    let bf_rows = inbox_rows(&harness.db, "ses-restart-parent").await?;
    assert_eq!(bf_rows.len(), 2, "both settled children must be backfilled");
    let mut bf_meta: HashMap<String, ox_schema::support::Record> = HashMap::new();
    for (kind, raw) in bf_rows {
        assert_eq!(kind, "synthetic");
        let payload: SyntheticPayload = serde_json::from_str(&raw)?;
        let meta = payload.metadata.expect("backfilled notice metadata");
        assert_eq!(meta.get("backfilled"), Some(&json!(true)));
        let cid = meta
            .get("childID")
            .and_then(Value::as_str)
            .expect("childID metadata")
            .to_owned();
        bf_meta.insert(cid, meta);
    }

    let bf_gen_meta = bf_meta.get("ses-bf-gen").expect("backfilled general");
    assert_eq!(bf_gen_meta.get("agent"), Some(&json!("general")));
    assert!(!bf_gen_meta.contains_key("reviewVerdict"));
    assert!(!bf_gen_meta.contains_key("reviewClassifications"));
    assert!(!bf_gen_meta.contains_key("blocksImplementation"));

    let bf_rev_meta = bf_meta.get("ses-bf-rev").expect("backfilled review");
    assert_eq!(bf_rev_meta.get("agent"), Some(&json!("review")));
    assert_eq!(bf_rev_meta.get("blocksImplementation"), Some(&json!(false)));
    assert_eq!(
        ReviewReport::from_metadata(bf_rev_meta),
        Some(ReviewReport {
            verdict: ReviewVerdict::Approved,
            classifications: vec![ReviewClassification::OutOfScope],
        })
    );

    harness.handle.join().await?;
    harness.jobs.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn review_dispatch_and_steer_record_review_started_generation() -> anyhow::Result<()> {
    let harness = setup_harness(4).await?;
    seed_root_session(&harness.bus, "ses-parent").await?;

    let defect = ReviewReport {
        verdict: ReviewVerdict::NeedsFix,
        classifications: vec![ReviewClassification::InScopeDefect],
    };
    let approved = ReviewReport {
        verdict: ReviewVerdict::Approved,
        classifications: Vec::new(),
    };

    // Case 1: Fresh review dispatch captures incremented write generation.
    harness
        .registry
        .apply_review_outcome("ses-parent", "prev-reviewer", Some(&defect));
    harness.registry.record_scope_write("ses-parent");

    let rev_out = harness
        .tool
        .execute(
            tool_ctx("ses-parent", Arc::clone(&harness.registry)),
            json!({
                "agent": "review",
                "description": "re-review after fix",
                "prompt": "verify fix",
            }),
        )
        .await;
    let rev_id = extract_child_id(&rev_out);
    harness
        .registry
        .apply_review_outcome("ses-parent", &rev_id, Some(&approved));
    assert_eq!(
        harness.registry.scope_status_for("ses-parent"),
        ScopeStatus::Blocked(WriteBlockReason::ReviewApproved),
        "new review started after fix write must clear prior unresolved defect"
    );

    // Case 2: Steering an already-running review child refreshes its start generation.
    harness.registry.reset_scope_gate("ses-parent");
    let running_rev_out = harness
        .tool
        .execute(
            tool_ctx("ses-parent", Arc::clone(&harness.registry)),
            json!({
                "agent": "rust-expert",
                "description": "running reviewer",
                "prompt": "initial review",
            }),
        )
        .await;
    let running_rev_id = extract_child_id(&running_rev_out);
    harness
        .registry
        .apply_review_outcome("ses-parent", "sibling-reviewer", Some(&defect));
    harness.registry.record_scope_write("ses-parent");

    let steer_out = harness
        .tool
        .execute(
            tool_ctx("ses-parent", Arc::clone(&harness.registry)),
            json!({
                "agent": "rust-expert",
                "sessionID": running_rev_id,
                "description": "re-check fix",
                "prompt": "check updated diff",
            }),
        )
        .await;
    assert!(steer_out.error.is_none(), "{:?}", steer_out.error);
    harness
        .registry
        .apply_review_outcome("ses-parent", &running_rev_id, Some(&approved));
    assert_eq!(
        harness.registry.scope_status_for("ses-parent"),
        ScopeStatus::Blocked(WriteBlockReason::ReviewApproved),
        "steered review after fix write must capture updated write generation"
    );

    harness.spawner.finish_child(&rev_id, Some("done")).await?;
    harness
        .spawner
        .finish_child(&running_rev_id, Some("done"))
        .await?;
    harness.handle.join().await?;
    harness.jobs.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn deliver_live_notice_fails_closed_when_child_agent_query_errors() -> anyhow::Result<()> {
    let harness = setup_harness(2).await?;
    seed_root_session(&harness.bus, "ses-parent").await?;
    harness
        .bus
        .publish(SessionEventData::SessionCreated {
            session_id: "ses-bad-agent".to_owned(),
            project_id: "proj-test".to_owned(),
            location: LocationRef {
                directory: "/tmp/ox-subagent-test".to_owned(),
                workspace_id: None,
            },
            subpath: None,
            parent_id: Some("ses-parent".to_owned()),
            slug: "bad-agent".to_owned(),
            title: Some("review".to_owned()),
            agent: Some("review".to_owned()),
            model: None,
            metadata: None,
            permissions: None,
            version: "0.1.3".to_owned(),
        })
        .await?;

    // Corrupt `agent` to a BLOB so `parent_exists` succeeds while `load_session_agent` errors.
    let conn = harness.db.acquire().await?;
    conn.execute(
        "UPDATE session_v2 SET agent = X'DEADBEEF' WHERE id = ?1",
        ("ses-bad-agent",),
    )
    .await?;
    drop(conn);

    let spawner = Arc::clone(&harness.spawner) as Arc<dyn SubagentSpawner>;
    let result = deliver_live_notice(
        &harness.handle,
        &spawner,
        &LiveNotice {
            parent_id: "ses-parent",
            child_id: "ses-bad-agent",
            description: "review",
            state: STATUS_COMPLETED,
            text: "REVIEW_VERDICT: APPROVED",
            registration: 1,
            cancelled: false,
        },
    )
    .await;
    assert_eq!(result, Err("unable to load child agent"));
    assert!(
        inbox_rows(&harness.db, "ses-parent").await?.is_empty(),
        "fail-closed agent lookup must not enqueue a stripped notice"
    );

    harness.handle.join().await?;
    harness.jobs.shutdown().await?;
    Ok(())
}
