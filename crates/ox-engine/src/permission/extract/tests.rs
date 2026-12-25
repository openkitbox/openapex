use std::path::Path;

use serde_json::{Value, json};

use super::{Extraction, extract};

fn extract_subagent(input: &Value) -> Option<Extraction> {
    extract("subagent", input, Path::new("/workspace"), false)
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
        extract("subagent", &input, Path::new("/workspace"), true),
        Some(Extraction {
            action: "mcp",
            resources: vec!["subagent".to_owned()],
            save: vec!["*".to_owned()],
        }),
        "MCP tool named `subagent` must authorize under `mcp`, not builtin `subagent`",
    );
}
