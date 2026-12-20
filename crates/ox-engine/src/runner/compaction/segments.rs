//! Independent flat summaries. The fold owns both in-flight futures, so an
//! error, cancellation or the outer deadline drops both without a task join.

use std::sync::atomic::Ordering;
use std::task::Poll;

use anyhow::Result;

use crate::mctx::attachment_ref;

use super::{AskSummary, ChatMessage, ModelRef, SessionError, SummaryRun, SummaryWire};

const CONCURRENCY: usize = 2;

pub(super) enum Output {
    Single(String),
    Consolidate { input: String, count: usize },
}

pub(super) async fn summarize(
    run: &SummaryRun<impl AskSummary>,
    model: &ModelRef,
    session_id: &str,
    rows: Vec<(i64, serde_json::Value)>,
    count_tokens: &(impl Fn(&str) -> usize + Sync),
    checkpoint_tokens: usize,
) -> Result<Output, SessionError> {
    let chunks = super::chunk_rows(&rows, count_tokens);
    if chunks.len() + usize::from(chunks.len() > 1) > run.remaining.load(Ordering::Relaxed) {
        return Err(super::request_limit());
    }
    if chunks.len() == 1 {
        let input = flat_input(rows.into_iter())?;
        return summarize_flat(run, model, session_id, input, Some(checkpoint_tokens))
            .await
            .map(Output::Single);
    }
    // Store only the boundaries; consume each owned row once, on demand.
    let mut segments = Vec::with_capacity(chunks.len());
    let mut lengths = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        let start = chunk.first().map_or(0, |(seq, _)| *seq);
        let end = chunk.last().map_or(0, |(seq, _)| *seq);
        segments.push((start, end, String::new()));
        lengths.push(chunk.len());
    }
    let mut rows = rows.into_iter();
    let mut pending = lengths.into_iter().zip(&mut segments);
    let mut active = Vec::with_capacity(CONCURRENCY);
    loop {
        while active.len() < CONCURRENCY
            && let Some((len, (_, _, summary))) = pending.next()
        {
            let input = flat_input(rows.by_ref().take(len))?;
            active.push(Box::pin(async move {
                *summary = summarize_flat(run, model, session_id, input, None).await?;
                Ok::<_, SessionError>(())
            }));
        }
        if active.is_empty() {
            break;
        }
        // Don't stall behind a slow earlier segment. Each future owns its
        // output slot, so completion order cannot affect the final transcript.
        let index = std::future::poll_fn(|cx| {
            for (index, task) in active.iter_mut().enumerate() {
                if let Poll::Ready(result) = task.as_mut().poll(cx) {
                    return Poll::Ready(result.map(|()| index));
                }
            }
            Poll::Pending
        })
        .await?;
        drop(active.swap_remove(index));
    }
    drop(active);
    Ok(Output::Consolidate {
        input: super::segment_details(&segments),
        count: segments.len(),
    })
}

fn flat_input(
    rows: impl Iterator<Item = (i64, serde_json::Value)>,
) -> Result<Vec<ChatMessage>, SessionError> {
    let messages: Vec<_> = rows
        .map(|(_, mut value)| {
            attachment_ref::strip_row_attachments(&mut value);
            crate::runner::step::decode_row_owned(value)
        })
        .collect::<Result<_>>()
        .map_err(|_| super::unknown_error("Invalid compaction input row"))?;
    Ok(super::flat_summary_input(&messages))
}

async fn summarize_flat(
    run: &SummaryRun<impl AskSummary>,
    model: &ModelRef,
    session_id: &str,
    messages: Vec<ChatMessage>,
    checkpoint_tokens: Option<usize>,
) -> Result<String, SessionError> {
    let mut request = super::summarization_request(model, messages);
    request.set_routing_session_id(session_id);
    let wire = SummaryWire::flat(&request, checkpoint_tokens);
    super::bounded_reply(request, wire, false, run).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::compaction::{
        ChatRequest, OverflowLadder, UnsupportedMedia, admission_error, admit,
        apply_compaction_budget, generate_summary,
    };
    use ox_llm::model_catalog::ModelCatalog;
    use ox_llm::model_catalog::RuntimeLimits;
    use std::time::Duration;
    use tokio::net::TcpListener;
    use tokio::sync::{mpsc, oneshot};

    async fn catalog() -> (std::sync::Arc<ModelCatalog>, TcpListener) {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let mut config = ox_llm::config::LlmConfig::default();
        config.providers.insert(
            "mock".into(),
            ox_llm::config::ProviderConfig {
                base_url: format!("http://{}", listener.local_addr().unwrap()),
                api_key: None,
                protocol: None,
                limits: Default::default(),
            },
        );
        (ModelCatalog::new(&config), listener)
    }

    async fn check(catalog: &ModelCatalog, budget: Duration) -> Result<Option<u64>, SessionError> {
        let mut request = ChatRequest::new("mock", vec![ChatMessage::user("private input")]);
        let mut ladder = OverflowLadder::new(None, super::super::SummaryShape::Flat);
        apply_compaction_budget(
            catalog,
            &mut request,
            "mock",
            &mut ladder,
            1.0,
            budget,
            None,
        )
        .await
        .map_err(admission_error)?;
        Ok(request.max_tokens)
    }

    #[tokio::test]
    async fn stale_admission_joins_discovery_then_uses_new_limits() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (catalog, listener) = catalog().await;
        let discovery = catalog.background_refresh().unwrap(); // holds the shared permit
        let endpoint = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut lines = BufReader::new(&mut socket).lines();
            while !lines.next_line().await.unwrap().unwrap().is_empty() {}
            let body =
                r#"{"data":[{"id":"mock","context_length":100000,"max_output_tokens":1234}]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        };
        let budget = Duration::from_secs(3);
        let (result, (), ()) = tokio::time::timeout(budget, async {
            tokio::join!(biased; check(&catalog, budget), discovery, endpoint)
        })
        .await
        .unwrap();
        assert_eq!(result.unwrap(), Some(1234));
        assert_eq!(check(&catalog, budget).await.unwrap(), Some(1234));
    }

    #[tokio::test]
    async fn stale_admission_rejects_refresh_timeout_and_failure() {
        let (catalog, listener) = catalog().await;
        let held = catalog.background_refresh().unwrap();
        assert_eq!(
            check(&catalog, Duration::ZERO).await.unwrap_err().kind,
            "compaction.catalog-timeout"
        );
        drop(held);
        drop(listener);
        assert_eq!(
            check(&catalog, Duration::from_secs(2))
                .await
                .unwrap_err()
                .kind,
            "compaction.catalog-refresh"
        );
    }

    type Reply = oneshot::Sender<Result<String, SessionError>>;
    struct Mock(mpsc::UnboundedSender<Reply>);
    impl AskSummary for Mock {
        async fn ask(
            &self,
            _: &mut ChatRequest,
            _: SummaryWire,
            emit: bool,
            _: &mut OverflowLadder,
        ) -> Result<String, SessionError> {
            assert!(!emit, "a segment must never publish deltas");
            let (reply, response) = oneshot::channel();
            self.0.send(reply).unwrap();
            response.await.unwrap()
        }
    }

    async fn fold(run: &SummaryRun<Mock>, n: i64) -> Result<String, SessionError> {
        let model = ModelRef {
            id: "mock".into(),
            provider_id: "mock".into(),
            variant: None,
        };
        let rows: Vec<_> = (1..=n).map(|seq| {
            let row = serde_json::json!({
                "id": seq.to_string(), "type": "synthetic", "text": seq.to_string(), "time": {"created": 0}
            });
            (seq, row)
        }).collect();
        let segments = summarize(
            run,
            &model,
            "session",
            rows,
            &|_| super::super::SEGMENT_TOKENS,
            3_123,
        )
        .await?;
        Ok(match segments {
            Output::Single(summary) => summary,
            Output::Consolidate { input, count } => {
                assert_eq!(count as i64, n, "each fixture row fills one segment");
                input
            }
        })
    }

    // Drive until a real pending send, then inspect its completion handles.
    async fn pending<F: Future + Unpin>(future: &mut F) {
        tokio::select! { biased;
            _ = future => panic!("fold ended before the mock answered"),
            () = std::future::ready(()) => {}
        }
    }

    #[tokio::test]
    async fn two_slots_complete_out_of_order_but_merge_in_order() {
        let (tx, mut requests) = mpsc::unbounded_channel();
        let run = SummaryRun::new(Mock(tx));
        let mut task = Box::pin(fold(&run, 3));
        pending(&mut task).await;
        let first = requests.try_recv().unwrap();
        let second = requests.try_recv().expect("two segments run concurrently");
        assert!(requests.is_empty(), "at most two requests may be active");
        second.send(Ok("## Objective\nsecond".into())).unwrap();
        pending(&mut task).await;
        requests
            .try_recv()
            .unwrap()
            .send(Ok("## Objective\nthird".into()))
            .unwrap();
        first.send(Ok("## Objective\nfirst".into())).unwrap();
        assert_eq!(
            task.await.unwrap(),
            "[seq 1..1]\n## Objective\nfirst\n\n[seq 2..2]\n## Objective\nsecond\n\n[seq 3..3]\n## Objective\nthird"
        );
    }

    #[tokio::test]
    async fn single_segment_renders_once() {
        let (tx, mut requests) = mpsc::unbounded_channel();
        let run = SummaryRun::new(Mock(tx));
        let mut task = Box::pin(fold(&run, 1));
        pending(&mut task).await;
        requests
            .try_recv()
            .unwrap()
            .send(Ok("## Objective\nonly".into()))
            .unwrap();
        assert_eq!(task.await.unwrap(), "## Objective\nonly");
        assert!(requests.is_empty(), "single segment needs no extra calls");
    }

    #[tokio::test]
    async fn cancellation_or_error_drops_inflight_requests() {
        for cancel in [true, false] {
            let (tx, mut requests) = mpsc::unbounded_channel();
            let run = SummaryRun::new(Mock(tx));
            let mut task = Box::pin(fold(&run, 3));
            pending(&mut task).await;
            let first = requests.try_recv().unwrap();
            let second = requests.try_recv().unwrap();
            if cancel {
                drop(task);
                assert!(second.is_closed(), "second request still running");
            } else {
                second
                    .send(Err(super::super::unknown_error("failed")))
                    .unwrap();
                assert!(task.await.is_err(), "must discard partial results");
            }
            assert!(first.is_closed(), "first request still running");
            assert!(requests.is_empty(), "no more work after a failure");
        }
    }

    #[tokio::test]
    async fn retries_share_the_budget_and_exhaustion_stops_both_slots() {
        let (tx, mut requests) = mpsc::unbounded_channel();
        let run = SummaryRun {
            sender: Mock(tx),
            remaining: 3usize.into(),
        };
        let mut task = Box::pin(fold(&run, 2));
        pending(&mut task).await;
        let first = requests.try_recv().unwrap();
        requests
            .try_recv()
            .unwrap()
            .send(Ok(String::new()))
            .unwrap();
        pending(&mut task).await;
        let nudge = requests.try_recv().unwrap();
        first.send(Ok(String::new())).unwrap();
        assert_eq!(task.await.unwrap_err().kind, "compaction.request-limit");
        assert!(nudge.is_closed(), "nudge should be cancelled");
        assert!(requests.is_empty(), "must not dispatch a fourth request");
    }

    #[tokio::test]
    async fn total_deadline_cancels_both_segments() {
        let (tx, mut requests) = mpsc::unbounded_channel();
        let run = SummaryRun::new(Mock(tx));
        let result = generate_summary(Duration::from_millis(10), fold(&run, 2)).await;
        assert_eq!(result.unwrap_err().0, "summary generation timed out");
        for _ in 0..2 {
            assert!(
                requests.try_recv().unwrap().is_closed(),
                "segment survived the fold deadline"
            );
        }
    }

    #[tokio::test]
    async fn unknown_session_window_is_not_a_below_threshold_skip() {
        use super::super::pressure_allows_fold;
        use ox_context::budget::{Budget, BudgetConfig};
        let unknown = Budget::derive(BudgetConfig::default(), None, Some(100_000));
        let (tx, requests) = mpsc::unbounded_channel();
        let run = SummaryRun::new(Mock(tx));
        let result = async {
            if pressure_allows_fold(&unknown, Some(90_000))? {
                return generate_summary(Duration::from_millis(10), fold(&run, 1))
                    .await
                    .map(Some);
            }
            Ok(None)
        }
        .await;
        assert!(
            requests.is_empty(),
            "pressure cannot send with unknown session capacity"
        );
        assert_eq!(result.unwrap_err().0, "session input capacity is unknown");
        assert!(
            pressure_allows_fold(&unknown, None).unwrap(),
            "non-pressure recovery uses its own route admission"
        );
        let known = Budget::derive(BudgetConfig::default(), Some(100_000), None);
        assert!(!pressure_allows_fold(&known, Some(79_999)).unwrap());
        assert!(pressure_allows_fold(&known, Some(80_000)).unwrap());
    }

    #[tokio::test]
    async fn admission_diagnostics_are_distinct_and_safe() {
        let mut request = ChatRequest::new("mock", vec![]);
        let unknown = RuntimeLimits {
            stale: false,
            ..Default::default()
        };
        let failures = [
            (
                admit(&mut request, unknown, 1.0, None).unwrap_err(),
                "summary shared context capacity is unknown",
            ),
            (UnsupportedMedia.into(), "summary media cannot be estimated"),
            (
                anyhow::anyhow!("untrusted response"),
                "summary request not admitted",
            ),
        ];
        for (error, expected) in failures {
            let error = admission_error(error);
            assert!(
                !error.message.contains("untrusted response"),
                "raw admission error"
            );
            let result = generate_summary(Duration::from_secs(1), async { Err(error) }).await;
            assert_eq!(result.unwrap_err().0, expected);
        }
    }

    #[test]
    fn flat_input_strips_attachment_payloads_into_placeholders() {
        use serde_json::json;
        let rows = [
            (
                1,
                json!({
                    "id": "msg_user", "type": "user", "time": {"created": 1},
                    "text": "see photo",
                    "files": [{"name": "shot.png", "mime": "image/png", "data": "QUJDREVGRw==", "source": {"type": "inline"}}]
                }),
            ),
            (
                2,
                json!({
                    "id": "msg_tool", "type": "assistant", "time": {"created": 2, "completed": 3},
                    "agent": "apex", "model": {"id": "m", "providerID": "p"},
                    "content": [{
                        "type": "tool", "id": "call_1", "name": "read", "time": {"created": 2},
                        "state": {
                            "status": "completed", "input": {"path": "a/b.png"},
                            "content": [
                                {"type": "text", "text": "read image"},
                                {"type": "file", "uri": "data:image/png;base64,QUJDREVGRw==", "mime": "image/png", "name": "a/b.png"}
                            ]
                        }
                    }]
                }),
            ),
        ];
        let messages = flat_input(rows.into_iter()).expect("attachment rows must decode");
        let rendered = serde_json::to_string(&messages).expect("serialize summary input");
        assert!(
            !rendered.contains("QUJDREVGRw==") && !rendered.contains("data:image"),
            "attachment payload must be stripped: {rendered}"
        );
        assert!(
            rendered.contains("[attachment ref=msg_user#files[0] shot.png (image/png)]"),
            "user attachment placeholder missing: {rendered}"
        );
        assert!(
            rendered.contains("[attachment ref=msg_tool#tool:call_1/1 a/b.png (image/png)]"),
            "tool attachment placeholder missing: {rendered}"
        );
    }
}
