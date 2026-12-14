//! Keep full tool schemas out of large requests until the model selects them.

use std::collections::HashSet;

use rah_api::{
    KernelHandle, async_trait,
    model::json_bytes,
    tools::{TOOL_SELECTION_NAME, Tool, ToolContext, ToolError, ToolInvoker},
};
use rah_protocol::{
    ContextItem, ModelRequest, PermissionLevel, ToolContent, ToolDefinition, ToolName, ToolOutput,
};
use serde_json::{Value, json};

const MAX_SELECTED: usize = 8;
const EAGER_TOOL: &str = "skills.load";

pub(super) struct SelectTools(pub KernelHandle);

#[async_trait]
impl Tool for SelectTools {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: ToolName::new(TOOL_SELECTION_NAME),
            description: "Call this function first to load tools by catalog ID. Only the function definitions in this request are callable. Selections replace earlier selections and expire on the next user turn.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "names": { "type": "array", "minItems": 1, "maxItems": MAX_SELECTED,
                               "items": { "type": "string" } }
                },
                "required": ["names"],
                "additionalProperties": false,
            }),
            permission: PermissionLevel::Read,
        }
    }

    async fn call(&self, input: Value, _cx: ToolContext) -> Result<ToolOutput, ToolError> {
        let invalid = || ToolError::InvalidInput(format!("provide 1–{MAX_SELECTED} exact names"));
        let names = input["names"].as_array().ok_or_else(invalid)?;
        if names.is_empty() || names.len() > MAX_SELECTED {
            return Err(invalid());
        }
        let definitions = ToolInvoker::new(self.0.clone()).definitions();
        let available: HashSet<&str> = definitions.iter().map(|tool| tool.name.as_str()).collect();
        let mut selected = Vec::with_capacity(names.len());
        for name in names {
            let name = name.as_str().ok_or_else(invalid)?;
            if name == TOOL_SELECTION_NAME || !available.contains(name) {
                return Err(ToolError::InvalidInput(format!(
                    "no selectable tool named `{name}`"
                )));
            }
            if !selected.contains(&name) {
                selected.push(name);
            }
        }
        Ok(ToolOutput {
            content: vec![ToolContent::Json(json!({"selected_tools": selected}))],
            is_error: false,
        })
    }
}

pub(super) fn shape(request: &mut ModelRequest, budget: usize) {
    let turn = request
        .items
        .iter()
        .rposition(|item| matches!(item, ContextItem::User { .. }));
    let selected = selection_history(&mut request.items, turn);
    let Some(index) = request
        .tools
        .iter()
        .position(|tool| tool.name.as_str() == TOOL_SELECTION_NAME)
    else {
        return;
    };
    let mut selector = request.tools.remove(index);
    if json_bytes(&request.tools).is_ok_and(|bytes| bytes <= budget) {
        return;
    }

    let current = turn.map_or(&[][..], |start| &request.items[start..]);
    let names = current
        .iter()
        .filter_map(|item| match item {
            ContextItem::User { text } | ContextItem::UserGuidance { text } => Some(text),
            _ => None,
        })
        .flat_map(|text| {
            text.split(|ch: char| !ch.is_ascii_alphanumeric() && !matches!(ch, '.' | '_' | '-'))
        });
    let available: HashSet<&str> = request
        .tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    let named: HashSet<_> = names
        .filter(|name| available.contains(name))
        .take(MAX_SELECTED)
        .collect();
    selector.input_schema["properties"]["names"]["items"]["enum"] = json!(
        request
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>()
    );

    request.tools.retain(|tool| {
        let name = tool.name.as_str();
        name == EAGER_TOOL || named.contains(name) || selected.contains(name)
    });
    request.tools.insert(0, selector);
}

/// Match by ID even when a response contains several calls before its
/// results. Only the last successful selection in this turn enables tools.
/// Older acknowledgements need not repeat the names in their arguments.
fn selection_history(items: &mut [ContextItem], turn: Option<usize>) -> HashSet<String> {
    let mut pending = HashSet::new();
    let mut latest = None;
    for (index, item) in items.iter_mut().enumerate() {
        match item {
            ContextItem::ToolCall { call_id, name, .. } if name.as_str() == TOOL_SELECTION_NAME => {
                pending.insert(call_id.as_str());
            }
            ContextItem::ToolResult { call_id, output }
                if pending.remove(call_id.as_str()) && !output.is_error =>
            {
                if selected_names(output).is_some() {
                    let outdated = if turn.is_some_and(|start| index > start) {
                        latest.replace(output)
                    } else {
                        Some(output)
                    };
                    if let Some(old) = outdated {
                        old.content[0] = ToolContent::Text("Selection expired.".into());
                    }
                }
            }
            ContextItem::ToolCall { .. } | ContextItem::ToolResult { .. } => {}
            _ => pending.clear(),
        }
    }
    latest
        .and_then(|output| selected_names(output))
        .unwrap_or_default()
        .iter()
        .filter_map(Value::as_str)
        .take(MAX_SELECTED)
        .map(str::to_owned)
        .collect()
}

fn selected_names(output: &ToolOutput) -> Option<&[Value]> {
    let [ToolContent::Json(value)] = output.content.as_slice() else {
        return None;
    };
    value.get("selected_tools")?.as_array().map(Vec::as_slice)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog() -> ModelRequest {
        let mut tools = vec![ToolDefinition {
            name: ToolName::new(TOOL_SELECTION_NAME),
            description: String::new(),
            input_schema: json!({ "type": "object" }),
            permission: PermissionLevel::Read,
        }];
        tools.extend(
            ["skills.load", "scene.read", "scene.edit"].map(|name| ToolDefinition {
                name: ToolName::new(name),
                description: "A detailed tool description. ".repeat(128),
                input_schema: json!({ "type": "object" }),
                permission: PermissionLevel::Read,
            }),
        );
        ModelRequest {
            tools,
            ..ModelRequest::default()
        }
    }

    fn names(request: &ModelRequest) -> Vec<&str> {
        request
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect()
    }

    #[test]
    fn abbreviated_catalog_preserves_explicit_tools_and_skills() {
        let mut request = catalog();
        request.items.push(ContextItem::User {
            text: "Use `scene.read`".into(),
        });
        let before = json_bytes(&request).unwrap();
        shape(&mut request, 1);
        assert_eq!(
            names(&request),
            [TOOL_SELECTION_NAME, "skills.load", "scene.read"]
        );
        assert_eq!(
            request.tools[0].input_schema["properties"]["names"]["items"]["enum"],
            json!(["skills.load", "scene.read", "scene.edit"])
        );
        assert!(json_bytes(&request).unwrap() < before);
    }

    #[test]
    fn a_selection_from_an_earlier_turn_or_unrelated_tool_does_not_restore_schemas() {
        let mut request = catalog();
        let result = |id: &str| ContextItem::ToolResult {
            call_id: id.into(),
            output: ToolOutput {
                content: vec![ToolContent::Json(json!({"selected_tools": ["scene.edit"]}))],
                is_error: false,
            },
        };
        request.items = vec![
            ContextItem::ToolCall {
                call_id: "old".into(),
                name: ToolName::new(TOOL_SELECTION_NAME),
                arguments: json!({}),
            },
            result("old"),
            ContextItem::User {
                text: "Begin".into(),
            },
            ContextItem::ToolCall {
                call_id: "new".into(),
                name: ToolName::new("scene.read"),
                arguments: json!({}),
            },
            result("new"),
        ];
        shape(&mut request, 1);
        assert_eq!(names(&request), [TOOL_SELECTION_NAME, "skills.load"]);
    }

    #[test]
    fn batched_selection_keeps_only_the_current_acknowledgement_detailed() {
        let mut request = catalog();
        let call = |id: &str, name: &str| ContextItem::ToolCall {
            call_id: id.into(),
            name: ToolName::new(name),
            arguments: json!({}),
        };
        let result = |id: &str, name: &str| ContextItem::ToolResult {
            call_id: id.into(),
            output: ToolOutput {
                content: vec![ToolContent::Json(json!({"selected_tools":[name]}))],
                is_error: false,
            },
        };
        request.items = vec![
            ContextItem::User {
                text: "Begin".into(),
            },
            call("1", TOOL_SELECTION_NAME),
            result("1", "scene.read"),
            call("2", TOOL_SELECTION_NAME),
            call("3", "scene.read"),
            result("2", "scene.edit"),
            result("3", "scene.read"),
        ];
        let latest = request.items[5..].to_vec();
        shape(&mut request, 1);
        assert_eq!(
            names(&request),
            [TOOL_SELECTION_NAME, "skills.load", "scene.edit"]
        );
        assert_eq!(request.items[5..], latest);
        assert!(
            matches!(&request.items[2], ContextItem::ToolResult { output, .. }
            if output.content == [ToolContent::Text("Selection expired.".into())])
        );
    }

    #[test]
    fn small_tool_free_and_policy_filtered_requests_keep_their_offer() {
        let mut small = catalog();
        shape(&mut small, usize::MAX);
        assert_eq!(names(&small), ["skills.load", "scene.read", "scene.edit"]);
        let copy = small.clone();
        shape(&mut small, 1);
        assert_eq!(small, copy);
        small.tools.clear();
        shape(&mut small, 1);
        assert!(small.tools.is_empty());
    }
}
