use agent_client_protocol::v1::schema::{ContentBlock, SessionUpdate};
use serde_json::json;

use super::{CompactionIds, ToolNames, UsageTracker, replay_message, translate_with_state};

#[test]
fn usage_tracker_combines_step_ended_and_usage_updated() {
    let tool_names = ToolNames::new();
    let mut compactions = CompactionIds::new();
    let mut usage = UsageTracker::new(Some(200_000));

    let step_one = translate_with_state(
        "session.step.ended",
        &json!({
            "sessionID": "ses_1",
            "cost": 0.015,
            "tokens": {
                "input": 1_000,
                "output": 250,
                "reasoning": 50,
                "cache": { "read": 500, "write": 100 }
            }
        }),
        &tool_names,
        &mut compactions,
        &mut usage,
    );
    assert_eq!(step_one.len(), 1, "step.ended should emit one UsageUpdate");
    let SessionUpdate::UsageUpdate(update) = &step_one[0] else {
        panic!("expected UsageUpdate, got {:?}", step_one[0]);
    };
    assert_eq!(update.used, 1_600);
    assert_eq!(update.size, 200_000);
    let cost = update.cost.as_ref().expect("initial step cost should seed");
    assert!((cost.amount - 0.015).abs() < f64::EPSILON);
    assert_eq!(cost.currency, "USD");

    let cumulative = translate_with_state(
        "session.usage.updated",
        &json!({
            "sessionID": "ses_1",
            "cost": 0.042,
            "tokens": {
                "input": 5_000,
                "output": 800,
                "reasoning": 100,
                "cache": { "read": 2_000, "write": 300 }
            }
        }),
        &tool_names,
        &mut compactions,
        &mut usage,
    );
    assert_eq!(
        cumulative.len(),
        1,
        "usage.updated should re-emit with updated cumulative cost"
    );
    let SessionUpdate::UsageUpdate(update) = &cumulative[0] else {
        panic!("expected UsageUpdate, got {:?}", cumulative[0]);
    };
    assert_eq!(update.used, 1_600, "used stays at last step context size");
    assert_eq!(update.size, 200_000);
    let cost = update.cost.as_ref().expect("cumulative cost should attach");
    assert!((cost.amount - 0.042).abs() < f64::EPSILON);
    assert_eq!(cost.currency, "USD");

    // Second step should keep the existing cumulative cost rather than
    // regressing to single-step cost.
    let step_two = translate_with_state(
        "session.step.ended",
        &json!({
            "sessionID": "ses_1",
            "cost": 0.01,
            "tokens": {
                "input": 2_400,
                "output": 100,
                "cache": { "read": 600, "write": 0 }
            }
        }),
        &tool_names,
        &mut compactions,
        &mut usage,
    );
    assert_eq!(step_two.len(), 1);
    let SessionUpdate::UsageUpdate(update) = &step_two[0] else {
        panic!("expected UsageUpdate, got {:?}", step_two[0]);
    };
    assert_eq!(update.used, 3_000);
    assert_eq!(update.size, 200_000);
    let cost = update
        .cost
        .as_ref()
        .expect("cumulative cost should be preserved");
    assert!((cost.amount - 0.042).abs() < f64::EPSILON);
}

#[test]
fn usage_direct_used_and_size_fallback() {
    let tool_names = ToolNames::new();
    let mut compactions = CompactionIds::new();
    let mut usage = UsageTracker::new(None);

    let direct = translate_with_state(
        "session.usage.updated",
        &json!({
            "used": 4_000,
            "size": 128_000,
            "cost": 0.12
        }),
        &tool_names,
        &mut compactions,
        &mut usage,
    );
    assert_eq!(direct.len(), 1);
    let SessionUpdate::UsageUpdate(update) = &direct[0] else {
        panic!("expected UsageUpdate, got {:?}", direct[0]);
    };
    assert_eq!(update.used, 4_000);
    assert_eq!(update.size, 128_000);
    let cost = update.cost.as_ref().expect("direct cost should attach");
    assert!((cost.amount - 0.12).abs() < f64::EPSILON);
    assert_eq!(cost.currency, "USD");

    let zero_size = translate_with_state(
        "session.usage.recorded",
        &json!({
            "used": 4_000,
            "size": 0,
            "cost": 0.12
        }),
        &tool_names,
        &mut compactions,
        &mut usage,
    );
    assert!(zero_size.is_empty(), "size == 0 must fail closed");
}

#[test]
fn usage_tracker_fails_closed_without_context_window() {
    let tool_names = ToolNames::new();
    let mut compactions = CompactionIds::new();

    for window in [None, Some(0)] {
        let mut usage = UsageTracker::new(window);
        let step = translate_with_state(
            "session.step.ended",
            &json!({
                "cost": 0.05,
                "tokens": { "input": 1_000, "cache": { "read": 200, "write": 50 } }
            }),
            &tool_names,
            &mut compactions,
            &mut usage,
        );
        assert!(
            step.is_empty(),
            "missing/zero context window must emit nothing on step.ended"
        );

        let updated = translate_with_state(
            "session.usage.updated",
            &json!({ "cost": 0.09 }),
            &tool_names,
            &mut compactions,
            &mut usage,
        );
        assert!(
            updated.is_empty(),
            "missing/zero context window must emit nothing on usage.updated"
        );
    }
}

#[test]
fn replay_user_handles_image_and_non_image_attachments() {
    let updates = replay_message(&json!({
        "type": "user",
        "text": "check these files",
        "files": [
            {
                "mime": "image/png",
                "data": "iVBORw0KGgo=",
                "name": "shot.png",
                "source": { "type": "inline" }
            },
            {
                "mime": "application/pdf",
                "data": "JVBERi0xLjQ=",
                "name": "spec.pdf",
                "source": { "type": "uri", "uri": "file:///tmp/spec.pdf" }
            },
            {
                "mime": "application/pdf",
                "data": "JVBERi0xLjQ=",
                "name": "inline.pdf",
                "source": { "type": "inline" }
            },
            {
                "mime": "text/plain",
                "data": "aGVsbG8=",
                "source": { "type": "inline" }
            },
            {
                "mime": "image/png",
                "data": "",
                "name": "empty.png",
                "source": { "type": "inline" }
            }
        ]
    }));

    assert_eq!(updates.len(), 6, "text plus 5 file attachments");

    let blocks: Vec<&ContentBlock> = updates
        .iter()
        .map(|update| match update {
            SessionUpdate::UserMessageChunk(chunk) => &chunk.content,
            other => panic!("expected UserMessageChunk, got {other:?}"),
        })
        .collect();

    match blocks[0] {
        ContentBlock::Text(text) => assert_eq!(text.text, "check these files"),
        other => panic!("expected text block, got {other:?}"),
    }

    match blocks[1] {
        ContentBlock::Image(image) => {
            assert_eq!(image.data, "iVBORw0KGgo=");
            assert_eq!(image.mime_type, "image/png");
        }
        other => panic!("expected Image block for image/png, got {other:?}"),
    }

    match blocks[2] {
        ContentBlock::ResourceLink(link) => {
            assert_eq!(link.uri, "file:///tmp/spec.pdf");
            assert_eq!(link.name, "spec.pdf");
            assert_eq!(link.description.as_deref(), Some("application/pdf"));
        }
        other => panic!("expected ResourceLink for PDF with URI, got {other:?}"),
    }

    match blocks[3] {
        ContentBlock::Text(text) => {
            assert_eq!(text.text, "[attached file: inline.pdf (application/pdf)]");
        }
        other => panic!("expected Text placeholder for PDF without URI, got {other:?}"),
    }

    match blocks[4] {
        ContentBlock::Text(text) => {
            assert_eq!(text.text, "[attached file: file (text/plain)]");
        }
        other => panic!("expected Text placeholder for unnamed text file, got {other:?}"),
    }

    match blocks[5] {
        ContentBlock::Text(text) => {
            assert_eq!(text.text, "[attached file: empty.png (image/png)]");
        }
        other => panic!("empty image data must not emit ImageContent, got {other:?}"),
    }
}
