use super::*;

#[test]
fn workflow_assembler_omits_code_mode_and_preserves_remaining_source_order() {
    let observed = WorkflowPromptAssembler::assemble(
        Some("mcp"),
        Some((
            vec![SkillSummary {
                id: "skill".into(),
                name: "Skill".into(),
                description: Some("description".into()),
            }],
            CatalogPolicy::Full,
        )),
        ObservedValue::Removed,
        "2026-12-27",
        "environment",
    );

    assert_eq!(
        observed.iter().map(|source| source.key).collect::<Vec<_>>(),
        vec![
            KEY_MCP,
            KEY_SKILLS,
            KEY_INSTRUCTIONS,
            KEY_DATE,
            KEY_ENVIRONMENT,
        ]
    );
    assert!(matches!(
        &observed[1].value,
        ObservedValue::Present(SourceValue::Skills { .. })
    ));
}

#[test]
fn prompt_rendering_contains_no_code_mode_text() {
    let observed = WorkflowPromptAssembler::assemble(
        None,
        None,
        ObservedValue::Removed,
        "2026-12-27",
        "environment",
    );
    let text = render_initial(&observed);
    assert!(!text.contains("Code Mode"), "{text}");
    assert!(!text.contains("execute scripts"), "{text}");
}

#[test]
fn degraded_skill_catalogs_do_not_require_missing_tools_or_ban_explicit_ids() {
    let skills = |size| {
        vec![SkillSummary {
            id: "demo".into(),
            name: "s".repeat(size),
            description: Some("d".repeat(SKILLS_CATALOG_BUDGET_BYTES)),
        }]
    };
    for size in [4, SKILLS_CATALOG_BUDGET_BYTES] {
        let entries = skills(size);
        let policy = SkillsPromptAssembler::admit_catalog(&entries, false).unwrap();
        let text = SkillsPromptAssembler::render_catalog(&entries, policy);
        assert!(text.contains("demo"), "{policy:?}");
        assert!(!text.contains("capability_search"), "{policy:?}");
        assert!(!text.contains("Use the skill tool"), "{policy:?}");
        if size == 4 {
            assert!(matches!(policy, CatalogPolicy::Shrunk { .. }));
            assert!(text.len() <= SKILLS_CATALOG_BUDGET_BYTES);
        } else {
            assert_eq!(policy, CatalogPolicy::Compact);
            assert_eq!(
                text.len(),
                SkillsPromptAssembler::compact_catalog_bytes(&entries)
            );
        }
    }
    let oversized = skills(SKILLS_HARD_BYTES);
    assert!(SkillsPromptAssembler::admit_catalog(&oversized, false).is_err());
    let discovery = SkillsPromptAssembler::admit_catalog(&oversized, true).unwrap();
    assert_eq!(discovery, CatalogPolicy::Discovery);
    assert!(
        SkillsPromptAssembler::render_catalog(&oversized, discovery).contains("capability_search")
    );
    let removed = removed_text(KEY_SKILLS).unwrap();
    assert!(!removed.contains("Do not use any previously listed skill"));
    let update =
        ox_tools::skill_prompt::render_catalog_update(&skills(4), &[], CatalogPolicy::Full);
    assert!(!update.contains("must not be used"), "{update}");
}
