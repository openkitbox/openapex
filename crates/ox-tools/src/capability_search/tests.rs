use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;

use serde_json::json;

use crate::contract::{Tool, ToolContext};
use crate::skill::SkillTool;
use crate::skills;

const TEST_HOME: &str = "OX_SKILL_SEARCH_TEST_HOME";

// Exercise both tools with real project/global precedence without mutating
// HOME in a process shared with other tests.
#[tokio::test]
async fn recommendations_match_catalog() -> io::Result<()> {
    let Some(home) = env::var_os(TEST_HOME) else {
        let home = env::temp_dir().join(ox_schema::id::id("ox-skills"));
        fs::create_dir(&home)?;
        let child = setup_and_run(&home);
        fs::remove_dir_all(home)?;
        let output = child?;
        let report = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && report.contains("1 passed"),
            "{report}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    };
    let mut registry = crate::contract::ToolRegistry::default();
    registry.register_all([Arc::new(SkillTool) as Arc<dyn Tool>]);
    let ctx = ToolContext {
        directory: PathBuf::from(home).join("project"),
        session_id: String::new(),
        assistant_message_id: String::new(),
        call_id: String::new(),
        cancellation: Default::default(),
        registry: registry.into(),
    };
    check_recommendations(ctx).await;
    Ok(())
}

fn setup_and_run(home: &Path) -> io::Result<Output> {
    let global = home.join(".ox/skills");
    let local = home.join("project/.ox/skills");
    fs::create_dir_all(&global)?;
    fs::create_dir_all(&local)?;
    fs::write(
        global.join("audit.md"),
        "---\ndescription: global audit\n---\nglobal body",
    )?;
    fs::write(
        local.join("audit.md"),
        "---\ndescription: local audit\nautoinvoke: false\n---\nmanual body",
    )?;
    fs::write(local.join("audit-plain.md"), "plain body")?;
    fs::write(
        local.join("visible.md"),
        "---\ndescription: audit guide\n---\nprivate body",
    )?;
    Command::new(env::current_exe()?)
        .args([
            "--exact",
            "capability_search::tests::recommendations_match_catalog",
        ])
        .env("HOME", home)
        .env(TEST_HOME, home)
        .output()
}

async fn check_recommendations(ctx: ToolContext) {
    let catalog = skills::list(&ctx.directory);
    let ids: Vec<_> = catalog.iter().map(|entry| entry.id.as_str()).collect();
    assert_eq!(ids, ["visible"]);
    for (id, body) in [("audit", "manual body"), ("audit-plain", "plain body")] {
        let loaded = SkillTool.execute(ctx.clone(), json!({"id": id})).await;
        let text = loaded.content.as_str().expect("explicit skill must load");
        assert!(text.contains(body), "wrong body for {id}: {text}");
    }
    let tool = super::run(&ctx, &json!({"query": "skill"}));
    assert!(
        tool.content
            .as_str()
            .is_some_and(|text| text.contains("- tool: skill [score ")),
        "registered tools must remain searchable: {tool:?}"
    );
    let found = super::run(&ctx, &json!({"query": "audit"}));
    let missed = super::run(&ctx, &json!({"query": "unmatched"}));
    let unknown = SkillTool.execute(ctx, json!({"id": "unknown"})).await;
    assert_eq!(
        (
            found.content.as_str(),
            missed.content.as_str(),
            unknown.error.as_deref()
        ),
        (
            Some(
                "Capabilities matching `audit`:\n- skill: visible (visible) [score 1] — audit guide"
            ),
            Some("No skills or tools matched `unmatched`. Available skills: visible."),
            Some("Unknown skill `unknown`. Available skills: visible"),
        )
    );
}
