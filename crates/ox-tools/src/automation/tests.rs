use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use serde_json::{Value, json};

use super::{AutomationService, AutomationTool, Operation};
use crate::agent::{AUTOMATION_TOOLS, Tools};
use crate::contract::{Tool, ToolContext, ToolRegistry};

#[test]
fn create_documents_required_fields_by_type() {
    let schema = Operation::Create.schema();
    for (parameter, branch) in [
        ("trigger", "type=at: at"),
        ("trigger", "type=every: every"),
        ("trigger", "type=cron: cron and tz"),
        ("action", "type=prompt: prompt"),
        ("action", "type=code: code"),
        ("action", "type=shell: command"),
    ] {
        let property = &schema["properties"][parameter];
        assert_eq!(property["type"], "object", "{parameter}: {property}");
        assert!(
            property["description"]
                .as_str()
                .is_some_and(|text| text.contains(branch)),
            "missing {branch} in {parameter}: {property}"
        );
    }
    assert_eq!(
        schema["required"],
        json!(["name", "trigger", "action"]),
        "{schema}"
    );

    let properties = &schema["properties"];
    assert_eq!(properties["name"]["type"], "string", "{schema}");
    assert_eq!(properties["expires"]["type"], "string", "{schema}");
    let timeout = &properties["timeout"];
    assert_eq!(
        timeout["anyOf"],
        json!([{ "type": "string" }, { "const": false }]),
        "timeout: {timeout}"
    );
    assert!(
        timeout["description"]
            .as_str()
            .is_some_and(|text| text.contains("code and shell")),
        "timeout must document its action types: {timeout}"
    );
    let state = &properties["state"];
    assert!(
        state.get("type").is_none(),
        "state accepts any JSON: {state}"
    );
    assert!(
        state["description"]
            .as_str()
            .is_some_and(|text| text.contains("null clears")),
        "state must document clearing with null: {state}"
    );
}

#[test]
fn automation_tools_advertise_only_timer_triggers() {
    let schema = Operation::Create.schema();
    let trigger = &schema["properties"]["trigger"]["description"];
    assert!(
        trigger
            .as_str()
            .is_some_and(|text| !text.contains("type=event")),
        "unexpected event trigger: {trigger}"
    );
    for operation in Operation::ALL {
        let description = operation.description();
        assert!(
            !description.to_ascii_lowercase().contains("event"),
            "unexpected event support: {description}"
        );
    }
    let tool = update_tool(Arc::new(Recording::default()));
    assert!(
        tool.guidance()
            .is_some_and(|text| text.contains("timers only")),
        "guidance must explain the timer restriction"
    );
}

#[test]
fn update_schema_requires_id_and_documents_optional_fields() {
    let schema = Operation::Update.schema();
    assert_eq!(schema["required"], json!(["id"]), "{schema}");

    let properties = &schema["properties"];
    assert_eq!(properties["id"]["type"], "string", "{schema}");
    assert_eq!(properties["name"]["type"], "string", "{schema}");

    let create = Operation::Create.schema();
    for parameter in ["trigger", "action"] {
        assert_eq!(
            properties[parameter], create["properties"][parameter],
            "{parameter} must match the create schema"
        );
    }

    for (parameter, wording) in [
        ("expires", "false clears the expiry"),
        ("timeout", "false clears the timeout"),
    ] {
        let property = &properties[parameter];
        assert_eq!(
            property["anyOf"],
            json!([{ "type": "string" }, { "const": false }]),
            "{parameter}: {property}"
        );
        assert!(
            property["description"]
                .as_str()
                .is_some_and(|text| text.contains(wording)),
            "missing {wording:?} in {parameter}: {property}"
        );
    }
    assert!(
        properties["timeout"]["description"]
            .as_str()
            .is_some_and(|text| text.contains("code and shell")),
        "timeout must document its action types: {}",
        properties["timeout"]
    );

    let state = &properties["state"];
    assert!(
        state.get("type").is_none(),
        "state accepts any JSON: {state}"
    );
    assert!(
        state["description"]
            .as_str()
            .is_some_and(|text| text.contains("null clears")),
        "state must document clearing with null: {state}"
    );
}

#[test]
fn operation_names_and_toolset_include_update() {
    assert_eq!(Operation::Update.name(), "automation_update");
    assert!(
        Operation::ALL.contains(&Operation::Update),
        "{:?}",
        Operation::ALL
    );
    let Tools::Only(names) = AUTOMATION_TOOLS else {
        panic!("automation toolset must be an allow-list: {AUTOMATION_TOOLS:?}");
    };
    assert!(
        names.contains(&"automation_update"),
        "automation_update missing from {names:?}"
    );
    assert_eq!(names.len(), 6, "{names:?}");
}

#[derive(Default)]
struct Recording {
    calls: Mutex<Vec<(String, String, Value)>>,
}

impl Recording {
    fn record(&self, operation: &str, session_id: &str, input: Option<&Value>) {
        self.calls.lock().expect("recording lock").push((
            operation.to_owned(),
            session_id.to_owned(),
            input.cloned().unwrap_or(Value::Null),
        ));
    }

    fn take_calls(&self) -> Vec<(String, String, Value)> {
        std::mem::take(&mut *self.calls.lock().expect("recording lock"))
    }
}

impl AutomationService for Recording {
    fn create<'a>(
        &'a self,
        session_id: &'a str,
        input: &'a Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + 'a>> {
        Box::pin(async move {
            self.record("create", session_id, Some(input));
            Ok(json!({ "operation": "create" }))
        })
    }

    fn update<'a>(
        &'a self,
        session_id: &'a str,
        input: &'a Value,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + 'a>> {
        Box::pin(async move {
            self.record("update", session_id, Some(input));
            Ok(json!({ "operation": "update" }))
        })
    }

    fn list<'a>(
        &'a self,
        session_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + 'a>> {
        Box::pin(async move {
            self.record("list", session_id, None);
            Ok(json!({ "operation": "list" }))
        })
    }

    fn pause<'a>(
        &'a self,
        session_id: &'a str,
        id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + 'a>> {
        Box::pin(async move {
            self.record("pause", session_id, Some(&json!(id)));
            Ok(json!({ "operation": "pause" }))
        })
    }

    fn resume<'a>(
        &'a self,
        session_id: &'a str,
        id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + 'a>> {
        Box::pin(async move {
            self.record("resume", session_id, Some(&json!(id)));
            Ok(json!({ "operation": "resume" }))
        })
    }

    fn delete<'a>(
        &'a self,
        session_id: &'a str,
        id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + 'a>> {
        Box::pin(async move {
            self.record("delete", session_id, Some(&json!(id)));
            Ok(json!({ "operation": "delete" }))
        })
    }
}

fn tool_context() -> ToolContext {
    ToolContext {
        session_id: "session-1".to_owned(),
        directory: PathBuf::from("/tmp/project"),
        assistant_message_id: "message-1".to_owned(),
        call_id: "call-1".to_owned(),
        cancellation: Default::default(),
        registry: Arc::new(ToolRegistry::default()),
    }
}

fn update_tool(service: Arc<dyn AutomationService>) -> AutomationTool {
    AutomationTool {
        operation: Operation::Update,
        service,
    }
}

#[tokio::test]
async fn update_requires_a_string_id_before_calling_the_service() {
    let recorder = Arc::new(Recording::default());
    let service: Arc<dyn AutomationService> = recorder.clone();
    let tool = update_tool(service);

    for input in [json!({}), json!({ "name": "renamed" }), json!({ "id": 7 })] {
        let output = tool.execute(tool_context(), input.clone()).await;
        assert_eq!(
            output.error.as_deref(),
            Some("automation id is required"),
            "input {input}: {output:?}"
        );
    }
    assert!(
        recorder.take_calls().is_empty(),
        "invalid update input must not reach the service"
    );
}

#[tokio::test]
async fn update_dispatches_the_full_input_to_update() {
    let recorder = Arc::new(Recording::default());
    let service: Arc<dyn AutomationService> = recorder.clone();
    let tool = update_tool(service);
    let input = json!({
        "id": "auto-1",
        "name": "nightly",
        "expires": false,
        "timeout": false,
        "state": { "lastSeen": "cursor" }
    });

    let output = tool.execute(tool_context(), input.clone()).await;
    assert!(output.error.is_none(), "{:?}", output.error);
    assert_eq!(output.content, json!({ "operation": "update" }));
    assert_eq!(
        recorder.take_calls(),
        vec![("update".to_owned(), "session-1".to_owned(), input)],
        "update must call only the update operation with the unmodified input"
    );
}
