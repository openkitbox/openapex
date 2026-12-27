//! Tool-schema wire types: the OpenAI `tools` array shapes.
//!
//! These live in the contract layer rather than in the engine's
//! `chat_completions::wire` so a tool crate can describe itself without
//! depending on the engine. `chat_completions::wire` re-exports them for the
//! chat request.

use serde::ser::SerializeMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Literal `"function"` discriminator used by [`ToolDef`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FunctionType {
    #[serde(rename = "function")]
    Function,
    #[serde(rename = "custom")]
    Custom,
}

/// A tool offered to the model (OpenAI tools array entry).
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ToolDef {
    /// Always `"function"` for ordinary tools and `"custom"` for text tools.
    #[serde(rename = "type")]
    pub kind: FunctionType,
    #[serde(default)]
    pub function: FunctionDef,
    /// The custom text definition, present only when `kind` is `Custom`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom: Option<CustomDef>,
}

impl Default for ToolDef {
    fn default() -> Self {
        Self::function("", "", Value::Null)
    }
}

impl ToolDef {
    /// A function tool with a JSON-Schema `parameters` object.
    pub fn function(
        name: impl Into<String>,
        description: impl Into<String>,
        parameters: Value,
    ) -> Self {
        Self {
            kind: FunctionType::Function,
            function: FunctionDef {
                name: name.into(),
                description: description.into(),
                parameters,
            },
            custom: None,
        }
    }

    /// A freeform text tool. The schema is retained for fallback protocols.
    pub fn custom(
        name: impl Into<String>,
        description: impl Into<String>,
        parameters: Value,
    ) -> Self {
        let name = name.into();
        let description = description.into();
        Self {
            kind: FunctionType::Custom,
            function: FunctionDef {
                name: name.clone(),
                description: description.clone(),
                parameters,
            },
            custom: Some(CustomDef { name, description }),
        }
    }
}

/// The provider-facing definition of a custom text tool.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CustomDef {
    pub name: String,
    pub description: String,
}

impl Serialize for ToolDef {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(2))?;
        match self.kind {
            FunctionType::Function => {
                map.serialize_entry("type", "function")?;
                map.serialize_entry("function", &self.function)?;
            }
            FunctionType::Custom => {
                map.serialize_entry("type", "custom")?;
                let custom = self.custom.as_ref().ok_or_else(|| {
                    serde::ser::Error::custom("custom tool is missing its custom definition")
                })?;
                map.serialize_entry(
                    "custom",
                    &CustomWire {
                        name: &custom.name,
                        description: &custom.description,
                        format: TextFormat,
                    },
                )?;
            }
        }
        map.end()
    }
}

#[derive(Serialize)]
struct CustomWire<'a> {
    name: &'a str,
    description: &'a str,
    format: TextFormat,
}

struct TextFormat;
impl Serialize for TextFormat {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(1))?;
        map.serialize_entry("type", "text")?;
        map.end()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FunctionDef {
    pub name: String,
    pub description: String,
    /// JSON Schema describing the `arguments` object.
    pub parameters: Value,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn custom_tool_serializes_as_custom_wire_without_function_schema() {
        let tool = ToolDef::custom("execute", "run code", json!({"type": "object"}));
        let value = serde_json::to_value(tool).expect("custom tool serializes");
        assert_eq!(
            value,
            json!({
                "type": "custom",
                "custom": {"name": "execute", "description": "run code", "format": {"type": "text"}}
            })
        );
    }

    #[test]
    fn function_tool_wire_bytes_remain_unchanged() {
        let tool = ToolDef::function("read", "read file", json!({"type": "object"}));
        let value = serde_json::to_value(tool).expect("function tool serializes");
        assert_eq!(
            value,
            json!({
                "type": "function",
                "function": {"name": "read", "description": "read file", "parameters": {"type": "object"}}
            })
        );
    }
}
