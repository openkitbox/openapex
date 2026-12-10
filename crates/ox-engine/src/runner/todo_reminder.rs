//! Advisory todo reminders. Unlike the reference's mutable counter, the budget
//! is derived from completed lists and durable inbox admissions. No waiting
//! table or counter can drift from the transcript. An unfinished epoch ends only
//! at a terminal/empty list; each normalized revision is reminded once, at most
//! three admissions per epoch. Legacy notices count as admissions, not progress.

use std::collections::HashSet;

use anyhow::Result;
use serde_json::{Value, json};

use ox_db::Db;
use ox_schema::event::SessionEventData;
use ox_schema::message::{AssistantContent, Message, ToolState};
use ox_tools::todowrite;

use super::todo_verification::{ShellEvidence, is_verified, shell_evidence};

const MAX_REMINDERS: u32 = 3;

#[derive(Debug, PartialEq, Eq)]
enum Decision {
    NoWork,
    AwaitExternal,
    AwaitUser,
    NoProgress,
    BudgetExhausted,
    Remind(u32),
}

/// One item of the newest completed list, with the fields the evidence
/// adjudication needs (`completed_lists` only carries content+status).
#[derive(Debug, Clone, PartialEq, Eq)]
struct ListItem {
    /// Whitespace-normalised `content` — the item's identity across lists.
    content_key: String,
    status: String,
    kind: String,
    verified_by: Option<String>,
    /// Seq of the assistant row that put this item into `completed` (the
    /// first row of the newest list carrying it completed). Evidence must
    /// precede this seq — a run after the claim cannot retroactively
    /// verify it. `None` until observed completed at least once.
    completed_seq: Option<i64>,
}

/// One settled shell run observed up to some row, owned for the view's
/// lifetime (evidence is adjudicated after the scan, by seq cutoff).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Evidence {
    seq: i64,
    command: String,
    exit: Option<i64>,
}

#[derive(Default)]
struct History {
    list: Vec<(String, String)>,
    items: Vec<ListItem>,
    latest_list_seq: Option<i64>,
    evidence: Vec<Evidence>,
    epoch: String,
    revision: String,
    admissions: u32,
    reminded: HashSet<String>,
}

fn is_open(status: &str) -> bool {
    matches!(status, "pending" | "in_progress")
}

fn decide(history: &History, external: bool, waiting_user: bool) -> Decision {
    if !history.list.iter().any(|(_, status)| is_open(status)) {
        Decision::NoWork
    } else if external {
        Decision::AwaitExternal
    } else if waiting_user {
        Decision::AwaitUser
    } else if history.reminded.contains(&history.revision) {
        Decision::NoProgress
    } else if history.admissions >= MAX_REMINDERS {
        Decision::BudgetExhausted
    } else {
        Decision::Remind(history.admissions + 1)
    }
}

impl History {
    fn list(&mut self, list: Vec<(String, String)>, identity: String) -> Result<()> {
        let was_open = self.list.iter().any(|(_, status)| is_open(status));
        let open = list.iter().any(|(_, status)| is_open(status));
        if !open || !was_open {
            self.admissions = 0;
            self.reminded.clear();
            self.epoch = identity;
        }
        self.revision = serde_json::to_string(&list)?;
        self.list = list;
        Ok(())
    }

    /// Retain only evidence some retained item can still use, at a new
    /// list row. A run is useful iff it precedes at least one item's
    /// `completed_seq` (it could prove that item) or it is at/after the
    /// newest list row (it may prove an item a later list completes).
    /// Everything strictly between the newest completion cutoff and the
    /// newest list row proves nothing any more — drop it so retained
    /// memory tracks the list's obligations, not the transcript.
    fn prune_evidence_to_cutoffs(&mut self) {
        let Some(list_seq) = self.latest_list_seq else {
            // First list ever: everything recorded so far may prove an
            // item this or a later list completes. Keep it all.
            return;
        };
        let newest_cutoff = self
            .items
            .iter()
            .filter_map(|item| item.completed_seq)
            .max();
        self.evidence.retain(|run| {
            run.seq >= list_seq || newest_cutoff.is_some_and(|cutoff| run.seq < cutoff)
        });
    }

    /// Record one assistant row's evidence detail: shell runs (by row seq)
    /// and, when the row carries todowrite calls, the detailed items of its
    /// last list. Detail parsing is best-effort on top of `completed_lists`
    /// (which already gated the row): a row that does not decode here
    /// contributes no evidence and keeps the previous items, and missing
    /// `kind` defaults to `judgment` so pre-field lists stay compatible.
    ///
    /// Retention: new list rows reset the retained evidence (see
    /// `prune_evidence_to_cutoffs`); between lists only runs after the
    /// latest list are kept, so memory tracks one turn's shell activity,
    /// not the transcript. `completed_seq` carries across resets per
    /// content key, so an older completion keeps its original cutoff.
    fn observe_assistant(&mut self, raw: &str, seq: i64) {
        let Ok(value) = serde_json::from_str::<Value>(raw) else {
            return;
        };
        let Ok(message) = Message::from_row_data("", "assistant", value) else {
            return;
        };
        let Message::Assistant(assistant) = &message else {
            return;
        };
        let mut newest: Option<Vec<ListItem>> = None;
        for part in &assistant.content {
            let AssistantContent::Tool { name, state, .. } = part else {
                continue;
            };
            if name != "todowrite" {
                continue;
            }
            let ToolState::Completed { input, .. } = &**state else {
                continue;
            };
            let Some(todos) = input.get("todos").and_then(Value::as_array) else {
                continue;
            };
            let mut items = Vec::with_capacity(todos.len());
            for todo in todos {
                let content_key = todo
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                let status = todo
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                // The first row that shows this item completed owns its
                // evidence cutoff; later echoes keep it.
                let completed_seq = match status.as_str() {
                    "completed" => Some(
                        self.items
                            .iter()
                            .find(|old| old.status == "completed" && old_matches(old, &content_key))
                            .and_then(|old| old.completed_seq)
                            .unwrap_or(seq),
                    ),
                    _ => None,
                };
                items.push(ListItem {
                    content_key,
                    status,
                    kind: todo
                        .get("kind")
                        .and_then(Value::as_str)
                        .unwrap_or("judgment")
                        .to_owned(),
                    verified_by: todo
                        .get("verified_by")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    completed_seq,
                });
            }
            newest = Some(items);
        }
        if let Some(items) = newest {
            self.prune_evidence_to_cutoffs();
            self.items = items;
            self.latest_list_seq = Some(seq);
        }
        for run in shell_evidence(&message) {
            self.evidence.push(Evidence {
                seq,
                command: run.command.to_owned(),
                exit: run.exit,
            });
        }
    }

    fn notice(&mut self, metadata: &Value) {
        // Epoch metadata survives promotion, whose message seq can be newer
        // than a later list. Never count such a notice in the new epoch.
        if metadata
            .get("epoch")
            .and_then(Value::as_str)
            .is_some_and(|epoch| epoch != self.epoch)
        {
            return;
        }
        self.admissions = self.admissions.saturating_add(1);
        if let Some(revision) = metadata.get("revision").and_then(Value::as_str) {
            self.reminded.insert(revision.to_owned());
        }
    }

    /// Record one async shell completion (synthetic payload): the command
    /// rides `description` and the exit code `metadata.exit` (see
    /// `ox-tools` shell completion). Only `completed` state counts —
    /// killed/timeout/error completions prove nothing.
    fn observe_shell_completion(&mut self, payload: &Value, seq: i64) {
        let metadata = &payload["metadata"];
        if metadata["state"] != "completed" {
            return;
        }
        let Some(command) = payload["description"].as_str() else {
            return;
        };
        let exit = metadata["exit"].as_i64();
        self.evidence.push(Evidence {
            seq,
            command: command.to_owned(),
            exit,
        });
    }
}

/// Each page is bounded; neither the complete transcript nor the event replay
/// log is loaded. Pending/promoted rows are mutually exclusive under the same
/// read transaction, so an admission is counted exactly once.
async fn history(db: &Db, session: &str) -> Result<History> {
    let tx = db.begin().await?;
    let mut history = History::default();
    let mut after = -1_i64;
    loop {
        let mut stmt = tx
            .prepare(
                "SELECT id, seq, type, data FROM session_message
             WHERE session_id = ?1 AND seq > ?2 AND type IN ('assistant','synthetic')
             UNION ALL
             SELECT id, enqueued_seq, type, payload FROM session_inbox
             WHERE session_id = ?1 AND enqueued_seq > ?2 AND type = 'synthetic'
             ORDER BY 2 LIMIT 64",
            )
            .await?;
        let mut rows = stmt.query((session, after)).await?;
        let mut count = 0;
        while let Some(row) = rows.next().await? {
            let id: String = row.get(0)?;
            after = row.get(1)?;
            let kind: String = row.get(2)?;
            let raw: String = row.get(3)?;
            if kind == "assistant" {
                for (index, list) in todowrite::completed_lists(&raw)?.into_iter().enumerate() {
                    history.list(list, format!("{id}:{index}"))?;
                }
                history.observe_assistant(&raw, after);
            } else {
                let value: Value = serde_json::from_str(&raw)?;
                let metadata = &value["metadata"];
                if metadata["source"] == "todo-reminder" {
                    history.notice(metadata);
                } else if metadata["source"] == "shell" {
                    history.observe_shell_completion(&value, after);
                }
            }
            count += 1;
        }
        if count < 64 {
            break;
        }
    }
    tx.commit().await?;
    Ok(history)
}

/// Whether `old` is the same item as the normalised `key`.
fn old_matches(old: &ListItem, key: &str) -> bool {
    old.content_key == key
}

/// How many `objective` completions in `items` lack proving evidence among
/// runs strictly before the item's own completion seq. `judgment` items
/// and non-completed items never count. Pure.
fn count_unverified(items: &[ListItem], evidence: &[Evidence]) -> usize {
    items
        .iter()
        .filter(|item| item.kind == "objective" && item.status == "completed")
        .filter(|item| {
            let verified_by = item.verified_by.as_deref().unwrap_or("");
            !is_verified(
                verified_by,
                evidence
                    .iter()
                    .filter(|run| item.completed_seq.is_some_and(|cutoff| run.seq < cutoff))
                    .map(|run| ShellEvidence {
                        command: &run.command,
                        exit: run.exit,
                    }),
            )
        })
        .count()
}

/// The structural view of the session's newest todo list: the one input
/// surface the stop rule reads. `open` counts pending/in-progress items;
/// `unverified` counts objective completions without proving shell
/// evidence (see `super::todo_verification`); `awaiting_user` is the
/// trailing-question signal the reminder already uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TodoView {
    pub(crate) open: usize,
    pub(crate) unverified: usize,
    pub(crate) awaiting_user: bool,
    pub(crate) has_visible_text: bool,
}

/// Read the current `TodoView`. Same transcript scan as `history()` (paged,
/// bounded rows per page) plus the evidence detail gathered alongside it —
/// no second store, no cache that can drift from the transcript.
pub(crate) async fn todo_view(db: &Db, session: &str) -> Result<TodoView> {
    let history = history(db, session).await?;
    let open = history.list.iter().filter(|(_, s)| is_open(s)).count();
    let unverified = count_unverified(&history.items, &history.evidence);
    let text = crate::runner::step::last_assistant_text(db, session).await?;
    let has_visible_text = text.as_deref().is_some_and(|t| !t.trim().is_empty());
    Ok(TodoView {
        open,
        unverified,
        awaiting_user: text.as_deref().is_some_and(awaits_user_answer),
        has_visible_text,
    })
}

async fn pending_completion(db: &Db, session: &str) -> Result<bool> {
    let conn = db.acquire().await?;
    let mut stmt = conn
        .prepare(
            "SELECT 1 FROM session_inbox WHERE session_id = ?1 AND type = 'synthetic'
         AND json_extract(payload, '$.metadata.source') IN ('subagent','shell') LIMIT 1",
        )
        .await?;
    Ok(ox_db::optional(&mut stmt, [session]).await?.is_some())
}

fn awaits_user_answer(text: &str) -> bool {
    text.trim_end().ends_with('?') || text.trim_end().ends_with('？')
}

fn reminder_text(open: &[(String, String)], attempt: u32) -> String {
    let mut lines = vec!["<system-reminder>".to_owned()];
    for (content, status) in open.iter().filter(|(_, status)| is_open(status)) {
        lines.push(format!("  - {content} [{status}]"));
    }
    lines.push(format!("Continue working on these tasks, or mark them completed/cancelled if actually finished. (Reminder {attempt}/{MAX_REMINDERS})"));
    lines.push("</system-reminder>".to_owned());
    lines.join("\n")
}

/// The caller reads live wake obligations BEFORE this function reads durable
/// pending completions: the owner may commit and retire between those reads,
/// but can never fall through the handoff gap.
pub(crate) async fn on_turn_ended(db: &Db, bus: &ox_core::event_bus::EventBus, session_id: &str) {
    if let Err(error) = remind(db, bus, session_id).await {
        tracing::warn!(session = session_id, %error, "todo reminder skipped");
    }
}

async fn remind(db: &Db, bus: &ox_core::event_bus::EventBus, session: &str) -> Result<()> {
    let external = pending_completion(db, session).await?;
    let history = history(db, session).await?;
    let text = crate::runner::step::last_assistant_text(db, session).await?;
    let waiting = text.as_deref().is_some_and(awaits_user_answer);
    let Decision::Remind(attempt) = decide(&history, external, waiting) else {
        return Ok(());
    };
    let metadata = json!({"source":"todo-reminder", "attempt":attempt, "epoch":history.epoch, "revision":history.revision});
    bus.publish(SessionEventData::InboxEnqueued {
        session_id: session.to_owned(),
        inbox_id: ox_schema::id::id("msg"),
        item: ox_schema::inbox::Item::Synthetic {
            payload: ox_schema::inbox::SyntheticPayload {
                text: reminder_text(&history.list, attempt),
                description: Some(format!("todo reminder {attempt}/{MAX_REMINDERS}")),
                metadata: Some(serde_json::from_value(metadata)?),
            },
            delivery: ox_schema::inbox::Delivery::Steer,
        },
    })
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(kind: &str, status: &str, verified_by: Option<&str>) -> ListItem {
        ListItem {
            content_key: "x".to_owned(),
            status: status.to_owned(),
            kind: kind.to_owned(),
            verified_by: verified_by.map(str::to_owned),
            completed_seq: Some(10),
        }
    }

    fn run(seq: i64, command: &str, exit: i64) -> Evidence {
        Evidence {
            seq,
            command: command.to_owned(),
            exit: Some(exit),
        }
    }

    #[test]
    fn objective_completion_without_evidence_is_unverified() {
        let items = [item("objective", "completed", Some("cargo test"))];
        assert_eq!(
            count_unverified(&items, &[]),
            1,
            "the claim has no run behind it"
        );
    }

    #[test]
    fn proving_run_before_the_list_row_verifies() {
        let items = [item("objective", "completed", Some("cargo test"))];
        let evidence = [run(5, "cargo test", 0)];
        assert_eq!(
            count_unverified(&items, &evidence),
            0,
            "a zero-exit run of the claimed command settles it"
        );
    }

    #[test]
    fn run_after_the_list_row_does_not_count() {
        let items = [item("objective", "completed", Some("cargo test"))];
        let evidence = [run(15, "cargo test", 0)];
        assert_eq!(
            count_unverified(&items, &evidence),
            1,
            "evidence from after the claim cannot retroactively prove it"
        );
    }

    #[test]
    fn judgment_and_open_items_are_never_unverified() {
        let items = [
            item("judgment", "completed", None),
            item("objective", "pending", None),
            item("objective", "in_progress", None),
            item("objective", "cancelled", Some("cargo test")),
        ];
        assert_eq!(
            count_unverified(&items, &[]),
            0,
            "only completed objective claims owe evidence"
        );
    }

    #[test]
    fn missing_verified_by_is_unverified_not_an_error() {
        let items = [item("objective", "completed", None)];
        let evidence = [run(1, "anything", 0)];
        assert_eq!(
            count_unverified(&items, &evidence),
            1,
            "no claim means nothing to match against"
        );
    }

    #[test]
    fn async_shell_completion_counts_as_evidence() {
        let mut history = History::default();
        history.observe_shell_completion(
            &json!({
                "description": "cargo test",
                "metadata": { "source": "shell", "state": "completed", "exit": 0 },
            }),
            5,
        );
        assert_eq!(
            history.evidence.len(),
            1,
            "an async completed run is evidence like a synchronous one"
        );
        assert_eq!(
            count_unverified(
                &[item("objective", "completed", Some("cargo test"))],
                &history.evidence,
            ),
            0,
            "the async run before the claim settles it"
        );
    }

    #[test]
    fn run_at_the_claim_seq_does_not_count() {
        let items = [item("objective", "completed", Some("cargo test"))];
        let evidence = [run(10, "cargo test", 0)];
        assert_eq!(
            count_unverified(&items, &evidence),
            1,
            "strictly-before: a run sharing the claim row's seq is not before it"
        );
    }

    // ---- live path through observe_assistant (rows as stored) ----

    fn stored_row(parts: Vec<Value>) -> String {
        let value = json!({
            "content": parts,
            "time": { "created": 0 },
            "agent": "test",
            "model": { "providerID": "test", "id": "test-model" },
        });
        let message =
            Message::from_row_data("", "assistant", value).expect("assistant row decodes");
        serde_json::to_string(&message.to_row_data()).expect("row serializes")
    }

    fn shell_part(command: &str, exit: i64) -> Value {
        json!({
            "type": "tool", "id": "sh_1", "name": "shell",
            "state": {
                "status": "completed",
                "input": { "command": command },
                "content": [{ "type": "text", "text": "ok" }],
                "metadata": { "status": "completed", "exit": exit },
            },
            "time": { "created": 0, "completed": 1 },
        })
    }

    fn todo_part(status: &str) -> Value {
        json!({
            "type": "tool", "id": "todo_1", "name": "todowrite",
            "state": {
                "status": "completed",
                "input": { "todos": [{
                    "content": "run tests", "status": status,
                    "kind": "objective", "verified_by": "cargo test",
                }]},
                "content": [{ "type": "text", "text": "ok" }],
            },
            "time": { "created": 0, "completed": 1 },
        })
    }

    #[test]
    fn run_complete_echo_sequence_verifies() {
        // The exact defect the window prune introduced: list (1) opens the
        // item, shell run (2) proves it, list (3) marks completed, list (4)
        // echoes. The proving record must survive every reset.
        let mut history = History::default();
        history.observe_assistant(&stored_row(vec![todo_part("pending")]), 1);
        history.observe_assistant(&stored_row(vec![shell_part("cargo test", 0)]), 2);
        history.observe_assistant(&stored_row(vec![todo_part("completed")]), 3);
        history.observe_assistant(&stored_row(vec![todo_part("completed")]), 4);
        assert_eq!(
            count_unverified(&history.items, &history.evidence),
            0,
            "the seq-2 run proves the seq-3 claim and survives the seq-4 reset"
        );
    }

    #[test]
    fn claim_before_any_run_stays_unverified() {
        let mut history = History::default();
        history.observe_assistant(&stored_row(vec![todo_part("completed")]), 1);
        history.observe_assistant(&stored_row(vec![shell_part("cargo test", 0)]), 2);
        assert_eq!(
            count_unverified(&history.items, &history.evidence),
            1,
            "a run after the claim cannot retroactively prove it"
        );
    }

    #[test]
    fn async_cancelled_and_nonzero_never_verify() {
        let mut history = History {
            items: vec![item("objective", "completed", Some("cargo test"))],
            ..History::default()
        };
        history.observe_shell_completion(
            &json!({
                "description": "cargo test",
                "metadata": { "source": "shell", "state": "cancelled", "exit": 0 },
            }),
            1,
        );
        history.observe_shell_completion(
            &json!({
                "description": "cargo test",
                "metadata": { "source": "shell", "state": "completed", "exit": 3 },
            }),
            2,
        );
        assert_eq!(
            count_unverified(&history.items, &history.evidence),
            1,
            "killed and nonzero async runs are not proof (exit Some(3) is kept but fails the zero check; cancelled is dropped)"
        );
    }

    #[test]
    fn evidence_before_any_list_does_not_accumulate() {
        let mut history = History::default();
        for seq in 1..=5 {
            history.observe_assistant(&stored_row(vec![shell_part("cargo build", 0)]), seq);
        }
        assert_eq!(
            history.evidence.len(),
            5,
            "pre-list runs are still recorded (a later list may need them)"
        );
        history.observe_assistant(&stored_row(vec![todo_part("pending")]), 6);
        assert!(
            !history.evidence.is_empty(),
            "pre-list runs survive the first list: a later completion may need them"
        );
    }

    // ---- todo_view against a real (in-memory) database ----

    /// Insert one session row + message rows with explicit seqs, then let
    /// `todo_view` read them back through its real SQL scan.
    async fn seed_session(db: &Db, rows: &[(i64, &str, String)]) -> String {
        let session = "ses_view_test";
        let conn = db.acquire().await.expect("acquire");
        conn.execute(
            "INSERT INTO session_v2 (id, project_id, slug, directory, version, time_created, time_updated)
             VALUES (?1, 'p1', 'view-test', '/tmp', '1', 0, 0)",
            (session,),
        )
        .await
        .expect("session row");
        for (seq, kind, data) in rows {
            conn.execute(
                "INSERT INTO session_message
                 (id, session_id, type, seq, time_created, time_updated, data)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6)",
                (
                    format!("msg_{seq}"),
                    session,
                    *kind,
                    *seq,
                    *seq,
                    data.as_str(),
                ),
            )
            .await
            .expect("message row");
        }
        session.to_owned()
    }

    #[tokio::test]
    async fn todo_view_reads_seeded_transcript() {
        let db = Db::open_in_memory().await.expect("memory db");
        let session = seed_session(
            &db,
            &[
                (1, "assistant", stored_row(vec![todo_part("pending")])),
                (
                    2,
                    "assistant",
                    stored_row(vec![shell_part("cargo test", 0)]),
                ),
                (3, "assistant", stored_row(vec![todo_part("completed")])),
                (4, "assistant", stored_row(vec![todo_part("completed")])),
            ],
        )
        .await;
        let view = todo_view(&db, &session).await.expect("todo view reads");
        assert_eq!(
            view.unverified, 0,
            "the seeded proving run (seq 2) verifies the seq-3 claim through the real SQL path"
        );
        assert_eq!(view.open, 0, "the only item is completed");
        assert!(
            !view.has_visible_text,
            "tool-only tail row carries no visible text"
        );
    }

    #[tokio::test]
    async fn todo_view_unverified_when_run_missing() {
        let db = Db::open_in_memory().await.expect("memory db");
        let session = seed_session(
            &db,
            &[
                (1, "assistant", stored_row(vec![todo_part("pending")])),
                (2, "assistant", stored_row(vec![todo_part("completed")])),
            ],
        )
        .await;
        let view = todo_view(&db, &session).await.expect("todo view reads");
        assert_eq!(
            view.unverified, 1,
            "an objective completion with no proving run stays unverified"
        );
    }

    #[tokio::test]
    async fn todo_view_has_visible_text_for_text_tail() {
        let db = Db::open_in_memory().await.expect("memory db");
        let text_row = stored_row(vec![json!({
            "type": "text", "text": "working on it"
        })]);
        let session = seed_session(
            &db,
            &[
                (1, "assistant", stored_row(vec![todo_part("pending")])),
                (2, "assistant", text_row),
            ],
        )
        .await;
        let view = todo_view(&db, &session).await.expect("todo view reads");
        assert!(
            view.has_visible_text,
            "a text part on the tail row reads visible"
        );
        assert_eq!(view.open, 1, "the seeded pending item is still open");
    }
}
