use super::{Mode, REVIEW_TOOLS, Tools, get, get_ignore_ascii_case, is_review_agent};

#[test]
fn get_ignore_ascii_case_normalizes_case_and_outer_whitespace() {
    for (given, expected_id, expected_mode) in [
        ("explore", "explore", Mode::Subagent),
        ("Explore", "explore", Mode::Subagent),
        (" REVIEW ", "review", Mode::Subagent),
        ("Rust-Expert", "rust-expert", Mode::Subagent),
        ("\tGeneral\n", "general", Mode::Subagent),
        ("DESIGNER", "designer", Mode::Subagent),
        ("apex", "apex", Mode::Primary),
        (" APEX ", "apex", Mode::Primary),
    ] {
        let agent = get_ignore_ascii_case(given)
            .unwrap_or_else(|| panic!("expected `{given}` to resolve to `{expected_id}`"));
        assert_eq!(agent.id, expected_id, "wrong id for `{given}`");
        assert_eq!(agent.mode, expected_mode, "wrong mode for `{given}`");
    }
}

#[test]
fn get_ignore_ascii_case_rejects_unknown_and_blank_ids() {
    for invalid in ["", "   ", "\t\n", "unknown", "explore-v2", "build"] {
        assert!(
            get_ignore_ascii_case(invalid).is_none(),
            "expected `{invalid}` to resolve to None"
        );
    }
}

#[test]
fn exact_get_remains_case_sensitive_and_untrimmed() {
    assert!(get("explore").is_some(), "canonical id must match");
    assert!(
        get("Explore").is_none(),
        "exact get must stay case-sensitive"
    );
    assert!(get(" explore ").is_none(), "exact get must not trim");
}

#[test]
fn review_agents_have_strictly_read_only_toolset() {
    let forbidden = [
        "shell",
        "write",
        "edit",
        "patch",
        "subagent",
        "todowrite",
        "ctx_memory",
        "ctx_note",
        "ctx_reduce",
        "question",
    ];
    for tool in forbidden {
        assert!(
            !REVIEW_TOOLS.contains(&tool),
            "REVIEW_TOOLS must exclude `{tool}`"
        );
    }
    for agent_id in ["review", "rust-expert"] {
        let agent = get(agent_id)
            .unwrap_or_else(|| panic!("built-in review agent `{agent_id}` must exist"));
        let Tools::Only(names) = agent.tools else {
            panic!("`{agent_id}` must use an explicit Tools::Only allow-list");
        };
        for tool in forbidden {
            assert!(
                !names.contains(&tool),
                "`{agent_id}` toolset must exclude `{tool}`"
            );
        }
    }
}

#[test]
fn is_review_agent_identifies_only_canonical_review_agents() {
    assert!(is_review_agent("review"), "review is a review agent");
    assert!(
        is_review_agent("rust-expert"),
        "rust-expert is a review agent"
    );
    for other in [
        "apex",
        "general",
        "explore",
        "designer",
        "",
        "REVIEW",
        "Rust-Expert",
        " review ",
    ] {
        assert!(
            !is_review_agent(other),
            "`{other}` must not classify as a review agent"
        );
    }
}
