use super::*;
use crate::runner::instructions;

#[test]
fn workflow_assembler_preserves_source_order_and_keys() {
    let observed = WorkflowPromptAssembler::assemble(
        Some("- read"),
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
            KEY_CODEMODE,
            KEY_MCP,
            KEY_SKILLS,
            KEY_INSTRUCTIONS,
            KEY_DATE,
            KEY_ENVIRONMENT,
        ]
    );
    assert!(matches!(
        &observed[2].value,
        ObservedValue::Present(SourceValue::Skills { .. })
    ));
}

#[test]
fn code_mode_updates_replace_the_script_subset_without_changing_direct_calls() {
    let observed = |catalog: &str| Observed {
        key: KEY_CODEMODE,
        value: ObservedValue::Present(SourceValue::CodeMode {
            catalog: catalog.into(),
        }),
    };
    let baseline = instructions::baseline(&[observed("- edit\n- read")]);
    let current = [observed("- read")];
    let initial = render_initial(&current);
    assert!(initial.contains("called directly"), "{initial}");
    assert!(initial.contains("`execute` scripts"), "{initial}");
    assert!(!initial.contains("cannot be called directly"), "{initial}");
    assert!(!initial.contains("Promise.allSettled"), "{initial}");

    let update = instructions::preview(&current, &[], Some(&baseline)).unwrap();
    let text = instructions::render_updates(&update.deltas);
    assert!(text.contains("supersedes"), "{text}");
    assert!(text.ends_with(&initial), "{text}");
    assert!(!text.contains("- edit"), "{text}");
    let removed = [Observed {
        key: KEY_CODEMODE,
        value: ObservedValue::Removed,
    }];
    assert!(render_initial(&removed).is_empty());
    let update = instructions::preview(&removed, &[], Some(&baseline)).unwrap();
    let text = instructions::render_updates(&update.deltas);
    assert!(text.contains("no longer available"), "{text}");
    assert!(text.contains("direct tool calls"), "{text}");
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
