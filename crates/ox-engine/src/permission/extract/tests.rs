use std::path::Path;

use serde_json::{Value, json};

use super::{Extraction, automation_create_call, extract};

fn extract_subagent(input: &Value) -> Option<Extraction> {
    extract("subagent", input, Path::new("/workspace"), false, None)
}

#[test]
fn automation_create_extracts_exact_action_resource() {
    let input = json!({
        "action": {"type": "prompt", "to": {"session": "target"}}
    });
    assert_eq!(
        automation_create_call(&input, Some("owner")),
        Extraction {
            action: "automation_create",
            resources: vec!["automation/create/prompt/target".to_owned()],
            save: vec!["automation/create/prompt/target".to_owned()],
        }
    );
}

#[test]
fn code_automation_resource_includes_each_scanned_tool() {
    let input = json!({
        "action": {
            "type": "code",
            "code": "tools.read({path: \"README.md\"}); tools.grep({pattern: \"grant\"});"
        }
    });
    let extraction = automation_create_call(&input, Some("owner"));
    assert_eq!(
        extraction.resources,
        vec![
            "automation/create/code/owner".to_owned(),
            "automation/create/code/owner/tool/grep".to_owned(),
            "automation/create/code/owner/tool/read".to_owned(),
        ]
    );
    assert_eq!(extraction.save, extraction.resources);
}

#[test]
fn automation_actions_fail_closed_for_unknown_kinds() {
    for tool in ["automation_create", "automation_update"] {
        let extracted = extract(
            tool,
            &json!({"action": {"type": "unknown"}}),
            Path::new("/workspace"),
            false,
            Some("owner"),
        );
        assert_eq!(
            extracted,
            Some(Extraction {
                action: "unknown",
                resources: vec!["*".to_owned()],
                save: Vec::new(),
            }),
            "{tool} must reject unknown action kinds",
        );
    }
}

#[test]
fn automation_update_fails_closed_when_action_is_missing() {
    assert_eq!(
        extract(
            "automation_update",
            &json!({"id": "aut_1"}),
            Path::new("/workspace"),
            false,
            Some("owner"),
        ),
        None
    );
}

#[test]
fn subagent_normalizes_builtin_subagents_to_canonical_lowercase() {
    for (given, canonical) in [
        ("Explore", "explore"),
        (" explore ", "explore"),
        (" REVIEW ", "review"),
        ("Rust-Expert", "rust-expert"),
        ("designer", "designer"),
        (" DESIGNER ", "designer"),
        ("general", "general"),
        ("\tGeneral\n", "general"),
    ] {
        let input = json!({
            "agent": given,
            "prompt": "inspect",
            "description": "check",
        });
        assert_eq!(
            extract_subagent(&input),
            Some(Extraction {
                action: "subagent",
                resources: vec![canonical.to_owned()],
                save: vec!["*".to_owned()],
            }),
            "builtin subagent `{given}` should normalize to `{canonical}`",
        );
    }
}

#[test]
fn subagent_preserves_trimmed_name_for_primary_and_unknown_agents() {
    for (given, preserved) in [
        ("Apex", "Apex"),
        (" Apex ", "Apex"),
        ("apex", "apex"),
        (" custom-agent ", "custom-agent"),
        ("Custom-Agent", "Custom-Agent"),
    ] {
        let input = json!({
            "agent": given,
            "prompt": "inspect",
            "description": "check",
        });
        assert_eq!(
            extract_subagent(&input),
            Some(Extraction {
                action: "subagent",
                resources: vec![preserved.to_owned()],
                save: vec!["*".to_owned()],
            }),
            "non-subagent `{given}` should stay trimmed as `{preserved}` for rule matching",
        );
    }
}

#[test]
fn subagent_fails_closed_on_invalid_agent_or_legacy_read_only() {
    let cases = [
        ("missing agent", json!({"prompt": "hi", "description": "d"})),
        ("null agent", json!({"agent": null})),
        ("empty agent", json!({"agent": ""})),
        ("blank spaces", json!({"agent": "   "})),
        ("blank tabs/newlines", json!({"agent": "\t\n"})),
        ("numeric agent", json!({"agent": 7})),
        ("boolean agent", json!({"agent": true})),
        ("array agent", json!({"agent": ["explore"]})),
        (
            "read_only true alongside valid agent",
            json!({"agent": "explore", "read_only": true}),
        ),
        (
            "read_only false alongside valid agent",
            json!({"agent": "explore", "read_only": false}),
        ),
        (
            "read_only null alongside valid agent",
            json!({"agent": "explore", "read_only": null}),
        ),
        ("read_only without agent", json!({"read_only": true})),
    ];

    for (label, input) in cases {
        let got = extract_subagent(&input);
        assert_eq!(
            got,
            Some(Extraction {
                action: "unknown",
                resources: vec!["*".to_owned()],
                save: Vec::new(),
            }),
            "case `{label}` with input {input} must fail closed",
        );
    }
}

#[test]
fn mcp_tool_named_subagent_uses_mcp_extraction() {
    let input = json!({"read_only": true});
    assert_eq!(
        extract("subagent", &input, Path::new("/workspace"), true, None),
        Some(Extraction {
            action: "mcp",
            resources: vec!["subagent".to_owned()],
            save: vec!["*".to_owned()],
        }),
        "MCP tool named `subagent` must authorize under `mcp`, not builtin `subagent`",
    );
}
