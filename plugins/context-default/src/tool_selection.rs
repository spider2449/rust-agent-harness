//! Keep full tool schemas out of large requests until the model selects them.

use std::collections::{BTreeMap, HashMap, HashSet};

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
pub(super) const SKILL_TOOL: &str = "skills.load";

pub(super) struct SelectTools(pub KernelHandle);

#[async_trait]
impl Tool for SelectTools {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: ToolName::new(TOOL_SELECTION_NAME),
            description: "Call this function first to load tools by catalog ID. Only the function definitions in this request are callable. Earlier selections may remain available until the next user turn. Select missing tools again and wait for their definitions.".into(),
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

type Preloads = BTreeMap<String, Vec<String>>;

pub(super) fn shape(request: &mut ModelRequest, budget: usize, rules: &Preloads) {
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

    selector.input_schema["properties"]["names"]["items"]["enum"] = json!(
        request
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>()
    );

    request.tools.insert(0, selector);
    retain_selected(request, turn, selected, budget, rules);
}

/// Drop optional schemas before overflow recovery shortens the history.
/// Keep the full name index so omitted tools can still be selected.
pub(super) fn drop_optional(request: &mut ModelRequest) {
    if !request
        .tools
        .iter()
        .any(|tool| tool.name.as_str() == TOOL_SELECTION_NAME)
    {
        return;
    }
    let turn = request
        .items
        .iter()
        .rposition(|item| matches!(item, ContextItem::User { .. }));
    let selected = selection_history(&mut request.items, turn);
    retain_selected(request, turn, selected, 0, &Preloads::new());
}

// Accept a release year attached to a product name, e.g. Maya2025.
fn matches_keyword(word: &str, keyword: &str) -> bool {
    let Some((prefix, suffix)) = word.split_at_checked(keyword.len()) else {
        return false;
    };
    prefix.eq_ignore_ascii_case(keyword)
        && (suffix.is_empty()
            || (suffix.len() == 4 && matches!(suffix.parse::<u16>(), Ok(2000..=2099))))
}

fn retain_selected(
    request: &mut ModelRequest,
    turn: Option<usize>,
    mut selected: Vec<Vec<String>>,
    budget: usize,
    rules: &Preloads,
) {
    let current = turn.map_or(&[][..], |start| &request.items[start..]);
    let messages = current.iter().filter_map(|item| match item {
        ContextItem::User { text } | ContextItem::UserGuidance { text } => Some(text),
        _ => None,
    });
    let names = messages.clone().flat_map(|text| {
        text.split(|ch: char| !ch.is_ascii_alphanumeric() && !matches!(ch, '.' | '_' | '-'))
    });
    let available: HashMap<_, _> = request
        .tools
        .iter()
        .map(|tool| (tool.name.as_str(), tool))
        .collect();
    let mut keep: HashSet<String> = names
        .filter(|name| *name != TOOL_SELECTION_NAME && available.contains_key(name))
        .take(MAX_SELECTED)
        .map(str::to_owned)
        .collect();
    keep.insert(TOOL_SELECTION_NAME.into());
    keep.insert(SKILL_TOOL.into());
    keep.extend(selected.pop().unwrap_or_default());

    // Match ASCII identifiers even next to CJK text. A mention can only
    // expose an already offered schema, never authorize or run a tool.
    let preload = rules
        .iter()
        .filter(|(keyword, _)| {
            !keyword.is_empty()
                && messages.clone().any(|text| {
                    text.split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
                        .any(|word| matches_keyword(word, keyword))
                })
        })
        .flat_map(|(_, names)| names)
        .filter(|name| {
            available.get(name.as_str()).is_some_and(|tool| {
                matches!(
                    tool.permission,
                    PermissionLevel::Read | PermissionLevel::None
                )
            })
        })
        .cloned();
    let mut optional = selected
        .into_iter()
        .rev()
        .flatten()
        .chain(preload)
        .peekable();

    // The latest batch is guaranteed even if it exceeds the catalog threshold.
    // Charge the exact JSON array size, including the selector and separators.
    if budget > 0 && optional.peek().is_some() {
        let required: Vec<_> = request
            .tools
            .iter()
            .filter(|tool| keep.contains(tool.name.as_str()))
            .collect();
        let mut remaining = budget.saturating_sub(json_bytes(&required).unwrap_or(usize::MAX));
        for name in optional {
            if remaining == 0 {
                break;
            }
            if keep.contains(&name) {
                continue;
            }
            let Some(tool) = available.get(name.as_str()) else {
                continue;
            };
            let Ok(bytes) = json_bytes(tool) else {
                continue;
            };
            if bytes < remaining {
                remaining -= bytes + 1;
                keep.insert(name);
            }
        }
    }
    request
        .tools
        .retain(|tool| keep.contains(tool.name.as_str()));
}

/// Match successful selections by call ID, including batched responses.
/// Keep only the newest acknowledgement detailed in the model context.
fn selection_history(items: &mut [ContextItem], turn: Option<usize>) -> Vec<Vec<String>> {
    let mut selections = Vec::new();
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
                if let Some(names) = selected_names(output) {
                    if turn.is_some_and(|start| index > start) {
                        selections.push(
                            names
                                .iter()
                                .filter_map(Value::as_str)
                                .take(MAX_SELECTED)
                                .map(str::to_owned)
                                .collect(),
                        );
                        if let Some(old) = latest.replace(output) {
                            old.content[0] = ToolContent::Text("Selected.".into());
                        }
                    } else {
                        output.content[0] = ToolContent::Text("Selection expired.".into());
                    }
                }
            }
            ContextItem::ToolCall { .. } | ContextItem::ToolResult { .. } => {}
            _ => pending.clear(),
        }
    }
    selections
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
    fn keyword_accepts_an_attached_release_year_but_not_partial_identifiers() {
        for word in ["Maya", "MAYA2025", "maya2023"] {
            assert!(matches_keyword(word, "maya"));
        }
        for word in [
            "MyMaya",
            "maya2",
            "maya2025tools",
            "maya_utils",
            "maya02025",
        ] {
            assert!(!matches_keyword(word, "maya"));
        }
    }

    #[test]
    fn preload_only_matches_current_user_keywords_and_read_only_definitions() {
        let rules = Preloads::from([(
            "blender".into(),
            vec!["scene.read".into(), "scene.edit".into(), "missing".into()],
        )]);
        let mut request = catalog();
        request.tools[3].permission = PermissionLevel::Write;
        // Leave room for both schemas so the permission check decides.
        let mut extra = request.tools[2].clone();
        extra.name = ToolName::new("other");
        request.tools.push(extra);
        let budget = json_bytes(&request.tools[1..]).unwrap() - 1;
        request.items = vec![
            ContextItem::User {
                text: "Blender".into(),
            },
            ContextItem::User {
                text: "myblender blender2 blender_utils".into(),
            },
            ContextItem::Assistant {
                text: "Blender".into(),
            },
        ];
        let mut unrelated = request.clone();
        shape(&mut unrelated, budget, &rules);
        assert_eq!(names(&unrelated), [TOOL_SELECTION_NAME, SKILL_TOOL]);
        request.items.push(ContextItem::UserGuidance {
            text: "查看BLENDER場景".into(),
        });
        shape(&mut request, budget, &rules);
        assert_eq!(
            names(&request),
            [TOOL_SELECTION_NAME, SKILL_TOOL, "scene.read"]
        );
        assert_eq!(request.tools[0], unrelated.tools[0]);
        drop_optional(&mut request);
        assert_eq!(request.tools, unrelated.tools);
    }

    #[test]
    fn preloads_yield_to_selected_tools_and_the_catalog_budget() {
        let rules = Preloads::from([("use".into(), vec!["scene.read".into()])]);
        let mut request = selected_catalog();
        let mut required = request.clone();
        shape(&mut required, 1, &rules);
        let budget =
            json_bytes(&required.tools).unwrap() + json_bytes(&request.tools[3]).unwrap() + 1;
        shape(&mut request, budget, &rules);
        assert_eq!(
            names(&request),
            [
                TOOL_SELECTION_NAME,
                SKILL_TOOL,
                "scene.edit",
                "scene.rig",
                "scene.render"
            ]
        );
        assert_eq!(json_bytes(&request.tools).unwrap(), budget);
    }

    #[test]
    fn abbreviated_catalog_preserves_explicit_tools_and_skills() {
        let mut request = catalog();
        request.items.push(ContextItem::User {
            text: "Use `scene.read`".into(),
        });
        let before = json_bytes(&request).unwrap();
        shape(&mut request, 1, &Preloads::new());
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
        shape(&mut request, 1, &Preloads::new());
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
        shape(&mut request, 1, &Preloads::new());
        assert_eq!(
            names(&request),
            [TOOL_SELECTION_NAME, "skills.load", "scene.edit"]
        );
        assert_eq!(request.items[5..], latest);
        assert!(
            matches!(&request.items[2], ContextItem::ToolResult { output, .. }
            if output.content == [ToolContent::Text("Selected.".into())])
        );
    }

    fn selected_catalog() -> ModelRequest {
        let mut request = catalog();
        for name in ["scene.rig", "scene.render", "scene.unused"] {
            let mut tool = request.tools[2].clone();
            tool.name = ToolName::new(name);
            request.tools.push(tool);
        }
        request.items.push(ContextItem::User {
            text: "Use scene.render".into(),
        });
        for (id, name, failed) in [
            ("1", "scene.read", false),
            ("2", "scene.edit", false),
            ("3", "scene.edit", false),
            ("4", "scene.rig", false),
            ("5", "scene.unused", true),
        ] {
            request.items.push(ContextItem::ToolCall {
                call_id: id.into(),
                name: ToolName::new(TOOL_SELECTION_NAME),
                arguments: json!({"names":[name]}),
            });
            request.items.push(ContextItem::ToolResult {
                call_id: id.into(),
                output: ToolOutput {
                    content: vec![ToolContent::Json(json!({"selected_tools":[name]}))],
                    is_error: failed,
                },
            });
        }
        request
    }

    #[test]
    fn earlier_selections_fit_newest_first_and_are_optional_on_overflow() {
        let mut request = selected_catalog();
        let mut mandatory = request.clone();
        shape(&mut mandatory, 1, &Preloads::new());
        assert_eq!(
            names(&mandatory),
            [TOOL_SELECTION_NAME, SKILL_TOOL, "scene.rig", "scene.render"]
        );
        let budget =
            json_bytes(&mandatory.tools).unwrap() + 1 + json_bytes(&request.tools[3]).unwrap();
        let mut tight = request.clone();
        shape(&mut tight, budget - 1, &Preloads::new());
        assert_eq!(tight, mandatory);
        shape(&mut request, budget, &Preloads::new());
        assert_eq!(json_bytes(&request.tools).unwrap(), budget);
        assert_eq!(
            names(&request),
            [
                TOOL_SELECTION_NAME,
                SKILL_TOOL,
                "scene.edit",
                "scene.rig",
                "scene.render"
            ]
        );
        drop_optional(&mut request);
        assert_eq!(request, mandatory);
    }

    #[test]
    fn same_turn_selections_accumulate_but_never_restore_filtered_tools() {
        let mut request = selected_catalog();
        let mut filtered = request.clone();
        filtered
            .tools
            .retain(|tool| tool.name.as_str() != "scene.edit");
        let budget = json_bytes(&request.tools[1..]).unwrap() - 1;
        shape(&mut request, budget, &Preloads::new());
        assert_eq!(
            names(&request),
            [
                TOOL_SELECTION_NAME,
                SKILL_TOOL,
                "scene.read",
                "scene.edit",
                "scene.rig",
                "scene.render"
            ]
        );
        let budget = json_bytes(&filtered.tools[1..]).unwrap() - 1;
        shape(&mut filtered, budget, &Preloads::new());
        assert_eq!(
            names(&filtered),
            [
                TOOL_SELECTION_NAME,
                SKILL_TOOL,
                "scene.read",
                "scene.rig",
                "scene.render"
            ]
        );
    }

    #[test]
    fn small_tool_free_and_policy_filtered_requests_keep_their_offer() {
        let mut small = catalog();
        shape(&mut small, usize::MAX, &Preloads::new());
        assert_eq!(names(&small), ["skills.load", "scene.read", "scene.edit"]);
        let copy = small.clone();
        shape(&mut small, 1, &Preloads::new());
        assert_eq!(small, copy);
        small.tools.clear();
        shape(&mut small, 1, &Preloads::new());
        assert!(small.tools.is_empty());
    }
}
