//! `ToolRegistry::register` must reject duplicate tool names without replacing
//! the already-registered tool or invalidating cached definitions.

use std::sync::Arc;

use ox_schema::wire::ToolDef;
use ox_tools::contract::{Tool, ToolContext, ToolFuture, ToolOutput, ToolRegistry};
use serde_json::{Value, json};

struct StubTool {
    name: &'static str,
    description: &'static str,
}

impl Tool for StubTool {
    fn name(&self) -> &str {
        self.name
    }

    fn definition(&self) -> ToolDef {
        ToolDef::function(self.name, self.description, json!({ "type": "object" }))
    }

    fn execute(&self, _ctx: ToolContext, _input: Value) -> ToolFuture<'_> {
        let description = self.description.to_owned();
        Box::pin(async move {
            ToolOutput {
                content: Value::String(description),
                error: None,
                metadata: None,
                attachments: None,
            }
        })
    }
}

#[test]
fn duplicate_register_returns_err_and_preserves_original_tool() {
    let mut registry = ToolRegistry::new();
    registry
        .register(Arc::new(StubTool {
            name: "sample",
            description: "original tool",
        }))
        .expect("first registration succeeds");

    let cached_before = registry.definitions_shared();

    let err = registry
        .register(Arc::new(StubTool {
            name: "sample",
            description: "duplicate replacement",
        }))
        .expect_err("duplicate registration must fail");
    assert!(
        err.to_string().contains("already registered"),
        "unexpected error: {err}"
    );

    let registered = registry
        .get("sample")
        .expect("original tool must remain registered");
    assert_eq!(
        registered.definition().function.description,
        "original tool"
    );
    assert!(
        Arc::ptr_eq(&cached_before, &registry.definitions_shared()),
        "failed duplicate registration must not invalidate definitions cache"
    );
}
