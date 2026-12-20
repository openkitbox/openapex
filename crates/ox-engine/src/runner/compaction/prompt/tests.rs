use crate::runner::compaction::{
    ChatMessage, ChatRequest, ModelRef, OverflowLadder, SummaryShape, admit, checkpoint_message,
    summarization_request,
};
use ox_llm::model_catalog::{Limit, RuntimeLimits};

fn model() -> ModelRef {
    ModelRef {
        id: "mock".into(),
        provider_id: "mock".into(),
        variant: None,
    }
}

fn known(tokens: u64) -> Limit {
    Limit::Known {
        tokens,
        source: "fixture",
    }
}

fn limits() -> RuntimeLimits {
    RuntimeLimits {
        stale: false,
        shared_context: known(100_000),
        output: known(4_000),
        ..Default::default()
    }
}

fn assert_target(request: &ChatRequest, tokens: u64) {
    let Some(ChatMessage::User { content }) = request.messages.last() else {
        panic!("missing final instruction");
    };
    let body = serde_json::to_string(request).unwrap();
    assert_eq!(body.matches("Output budget:").count(), 1);
    assert!(
        content
            .as_str()
            .ends_with(&format!("Output budget: at most {tokens} tokens.")),
        "missing {tokens}-token target"
    );
    assert_eq!(body.matches("<template>\\n## Objective").count(), 1);
    assert!(body.contains("`[attachment ref=...]` placeholder verbatim"));
}

#[test]
fn first_and_update_follow_the_tighter_limit_on_every_attempt() {
    for (input, marker) in [
        ("new".into(), "You MUST summarize"),
        (
            checkpoint_message("old", ""),
            "Update the existing checkpoint",
        ),
    ] {
        let mut request = summarization_request(&model(), vec![ChatMessage::user(input)]);
        admit(&mut request, limits(), 1.0, Some(3_123)).unwrap();
        assert!(serde_json::to_string(&request).unwrap().contains(marker));
        assert_eq!(request.max_tokens, Some(4_000));
        assert_target(&request, 3_123);
        let mut ladder = OverflowLadder::new(request.max_tokens, SummaryShape::Flat);
        assert!(ladder.descend(&mut request));
        admit(&mut request, limits(), 1.0, Some(3_123)).unwrap();
        assert_target(&request, 2_800);
        super::append_nudge(&mut request).unwrap();
        admit(&mut request, limits(), 1.0, Some(3_123)).unwrap();
        assert_target(&request, 2_800);
    }
}

#[test]
fn prefixed_admission_counts_the_target_but_keeps_the_live_prefix() {
    use crate::runner::compaction::{PrefixRequest, build_prefixed_summary_request};
    use crate::runner::request_budget;

    let mut request = build_prefixed_summary_request(
        PrefixRequest {
            model: &model(),
            system_static: "live",
            instructions: "rules",
            head: &[Some("head")],
            region: &[],
            tail: Some("tail"),
            instruction_update: None,
            recall: None,
            tools: &Default::default(),
            role_prompt: super::COMPACTION_SYSTEM,
            instruction: &super::for_rows(&[]),
            reasoning_effort: None,
        },
        "session",
    );
    request.max_tokens = Some(4_000);
    let before = request_budget::measure(&request, 1.0).unwrap();
    let mut tight = limits();
    tight.input = known(before.guarded_input);
    let error = admit(&mut request, tight, 1.0, Some(3_123)).unwrap_err();
    assert!(
        error.is::<request_budget::NeedsCompaction>(),
        "the target must count toward the input cap"
    );
    admit(&mut request, limits(), 1.0, Some(3_123)).unwrap();
    assert_target(&request, 3_123);
    assert_eq!(
        request.messages[..4],
        [
            ChatMessage::system("live"),
            ChatMessage::system("rules"),
            ChatMessage::user("head"),
            ChatMessage::user("tail")
        ]
    );
}

#[tokio::test]
async fn intermediate_chunks_get_route_reserve_not_checkpoint_clamp() {
    use crate::runner::compaction::{AskSummary, SessionError, SummaryRun, SummaryWire, segments};

    struct Check(u64);
    impl AskSummary for Check {
        async fn ask(
            &self,
            request: &mut ChatRequest,
            wire: SummaryWire,
            _: bool,
            _: &mut OverflowLadder,
        ) -> Result<String, SessionError> {
            admit(request, limits(), 1.0, wire.checkpoint_tokens).unwrap();
            assert_target(request, self.0);
            Ok("## Objective\n- Complete the work".into())
        }
    }
    for (chunks, target) in [(1, 3_123), (2, 4_000)] {
        let rows = (1..=chunks).map(|seq| (seq, serde_json::json!({
            "id": seq.to_string(), "type": "synthetic", "text": "content", "time": {"created": 0}
        }))).collect();
        let output = segments::summarize(
            &SummaryRun::new(Check(target)),
            &model(),
            "session",
            rows,
            &|_| super::super::SEGMENT_TOKENS,
            3_123,
        )
        .await
        .unwrap();
        assert_eq!(matches!(output, segments::Output::Single(_)), chunks == 1);
    }
}

#[test]
fn truncation_preserves_only_complete_lines() {
    use crate::runner::compaction::{TRUNCATION_MARKER, clamp_summary};
    let keep = "## Objective\n- 已完成";
    let summary = format!("{keep}\n- {}", "more".repeat(100));
    let result = clamp_summary(summary, keep.len() + 1 + TRUNCATION_MARKER.len(), &str::len);
    assert_eq!(result, format!("{keep}{TRUNCATION_MARKER}"));
    assert!(super::filled(&result));
}

#[test]
fn budget_echo_is_not_a_filled_section() {
    assert!(!super::filled(
        "## Objective\n- Output budget: at most 3123 tokens."
    ));
    assert!(super::filled(
        "## Objective\n- Review a budget of 3123 tokens."
    ));
}
