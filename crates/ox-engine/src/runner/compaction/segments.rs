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
