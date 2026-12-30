use super::{Mode, REVIEW_TOOLS, Tools, get, get_ignore_ascii_case};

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
fn review_agents_have_no_shell_tool() {
    assert!(!REVIEW_TOOLS.contains(&"shell"));
    let Tools::Only(names) = get("review").unwrap().tools else {
        panic!("review must use an explicit allow-list");
    };
    assert!(!names.contains(&"shell"));
}
