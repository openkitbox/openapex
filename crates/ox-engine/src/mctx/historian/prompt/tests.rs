use super::*;
use crate::mctx::historian_validate::{self, CheckpointSlice, ChunkView, ValidateOptions};
use ox_schema::support::ModelRef;

#[test]
fn flat_fold_requires_progress_even_when_the_whole_chunk_is_unfinished() {
    let model = ModelRef {
        id: "model".into(),
        provider_id: "provider".into(),
        variant: None,
    };
    let request = historian_request_with_prompt(&model, "[7] U: Investigate the failure", None);
    let Some(ChatMessage::System { content }) = request.messages.first() else {
        panic!("flat fold lost its historian role prompt");
    };
    for rule in [
        "### Coverage",
        "nonempty prefix",
        "without gaps or overlaps",
        "one contiguous unfinished suffix",
        "first uncovered displayed ordinal",
        "one in-progress compartment",
        "unresolved",
        "never claim completion",
        "For a checkpoint slice, follow the slice-specific instructions",
        "omit `<unprocessed_from>`",
    ] {
        assert!(content.contains(rule), "missing coverage rule: {rule}");
    }
    for conflict in [
        "leave the unfinished portion out",
        "Every displayed raw message ordinal MUST",
        "completed logical work units",
        "always cover the entire slice",
    ] {
        assert!(!content.contains(conflict), "conflicting rule: {conflict}");
    }
}

#[test]
fn prefix_and_repairs_defer_to_the_same_coverage_rules() {
    let inputs = CompartmentPromptInputs {
        seed_examples: "",
        session_references: "",
        project_memory: "",
        user_profile: "",
        input_source: "[7] U: Investigate the failure",
        memory_enabled: true,
        user_observations_requested: true,
        extraction_free: false,
    };
    let blocks = [ChunkBlock {
        start_ordinal: 7,
        end_ordinal: 7,
        role: "user",
    }];
    let prefix = build_prefixed_instruction(&inputs, &blocks);
    assert!(prefix.contains("[7-7] user"), "missing ordinal index");
    assert!(
        prefix.contains("### Coverage"),
        "missing coverage reference"
    );
    for conflict in ["cover every line", "when the range ends mid-topic"] {
        assert!(!prefix.contains(conflict), "conflicting rule: {conflict}");
    }
    for base in [prefix, build_compartment_agent_prompt(&inputs)] {
        let repaired = build_historian_repair_prompt(&base, "<output/>", "no compartments");
        let extra = repaired
            .strip_prefix(&base)
            .expect("preserve original input");
        assert!(extra.contains("### Coverage"), "repair lost coverage rules");
        for conflict in ["Do not skip any displayed", "intentionally left"] {
            assert!(!extra.contains(conflict), "conflicting rule: {conflict}");
        }
    }
}

fn compartment(start: i64, end: i64) -> String {
    format!(
        r#"<compartment start="{start}" end="{end}" title="Investigating failure" episode_type="investigation" importance="50"><p1>I reproduced the failure; the cause is still unknown.</p1><p2>Cause unknown.</p2><p3>Investigating.</p3><p4/></compartment>"#
    )
}

#[test]
fn validation_requires_a_nonempty_prefix_and_an_exact_tail_boundary() {
    let chunk = ChunkView {
        start_ordinal: 7,
        end_ordinal: 10,
        line_ordinals: &[7, 9, 10],
        present_ordinals: &[7, 9, 10],
        tool_only_ranges: &[],
        completed_tool_arcs: &[],
    };
    let validate = |body: &str| {
        let xml = format!("<output>{body}</output>");
        historian_validate::validate_historian_output(&xml, &chunk, &[], ValidateOptions::default())
    };
    let full = validate(&compartment(7, 10)).expect("one in-progress compartment advances");
    assert_eq!(full.unprocessed_from, 11, "entire unfinished chunk folded");
    let first = compartment(7, 7);
    validate(&format!("{first}<unprocessed_from>9</unprocessed_from>"))
        .expect("suffix starts at next displayed ordinal, not the next integer");
    for invalid in [
        "<unprocessed_from>7</unprocessed_from>".to_owned(),
        format!("{first}<unprocessed_from>8</unprocessed_from>"),
        format!("{first}{}", compartment(10, 10)),
        format!("{first}{}", compartment(7, 10)),
        first,
    ] {
        assert!(validate(&invalid).is_err(), "accepted {invalid}");
    }
}

#[test]
fn checkpoint_slice_requires_full_coverage_without_a_suffix_marker() {
    let validate = |body: &str| {
        let xml = format!("<output>{body}</output>");
        let slice = CheckpointSlice {
            index: 0,
            text: &xml,
        };
        historian_validate::validate_checkpoint_slices(7, 1, &[slice])
    };
    let full = compartment(7, 7);
    validate(&full).expect("full slice covers the checkpoint ordinal");
    validate(&compartment(7, 9)).expect_err("cannot extend past the checkpoint ordinal");
    validate(&format!("{full}<unprocessed_from>8</unprocessed_from>"))
        .expect_err("even a marker after the slice is forbidden");
}
