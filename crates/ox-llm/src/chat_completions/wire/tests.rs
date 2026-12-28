use super::*;
use serde_json::json;

#[test]
fn chat_completions_falls_back_custom_tool_to_function_wire() {
    let mut request = ChatRequest::new("deepseek-chat", vec![ChatMessage::user("hello")]);
    request.tools = std::sync::Arc::new(vec![ToolDef::custom(
        "execute",
        "run code",
        json!({
            "type": "object",
            "properties": {"code": {"type": "string"}},
            "required": ["code"]
        }),
    )]);

    let body = serde_json::to_value(&request).expect("chat request serializes");
    assert_eq!(
        body["tools"][0],
        json!({
            "type": "function",
            "function": {
                "name": "execute",
                "description": "run code",
                "parameters": {
                    "type": "object",
                    "properties": {"code": {"type": "string"}},
                    "required": ["code"]
                }
            }
        })
    );
}

#[test]
fn chat_completions_keeps_function_tool_wire() {
    let mut request = ChatRequest::new("deepseek-chat", vec![ChatMessage::user("hello")]);
    request.tools = std::sync::Arc::new(vec![ToolDef::function(
        "read",
        "read file",
        json!({"type": "object"}),
    )]);

    let body = serde_json::to_value(&request).expect("chat request serializes");
    assert_eq!(
        body["tools"][0],
        json!({
            "type": "function",
            "function": {"name": "read", "description": "read file", "parameters": {"type": "object"}}
        })
    );
}
