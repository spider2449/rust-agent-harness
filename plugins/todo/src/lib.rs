//! `todo`: a to-do list per session that the model keeps while it works.
//!
//! The plugin provides two tools and one view:
//!
//! - `todo.write` replaces the session's list with the items it is sent,
//!   each with a status (`pending`, `in_progress`, `completed` or `cancelled`).
//!   Each write replaces the entire list, goal and current decisions.
//! - `todo.read` returns the session's list, for a model whose history no
//!   longer holds its last `todo.write`.
//! - The `list` view (ADR 0062) shows the list of the session open in the
//!   window, read-only, and is announced with `UiChanged` after each write.
//!
//! Tool input is untrusted: items are checked against [`MAX_ITEMS`] and
//! [`MAX_ITEM_CHARS`], and whitespace is folded to single spaces. Both tools
//! declare permission `none`; the list lives in this plugin's memory and has
//! no effect outside it.
//!
//! The lists are kept in memory. A session whose list is not known (after a
//! restart, or in a fork) is rebuilt from its log through the `session`
//! service, if one is mounted: the last `todo.write` that succeeded (no
//! error, effect not `uncertain`) wins. Rebuilding only reads the log; nothing is executed again.
//!
//! Set `auto_update` to false to omit the model's task maintenance instructions.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
};

use rah_api::{
    KernelHandle, Plugin, PluginError, PluginId, PluginManifest, Scope, async_trait,
    hooks::ModelBeforeRequest,
    session::SESSION,
    tools::{TOOLS_SERVICE, Tool, ToolContext, ToolError, provide_tools},
    ui::{
        Node, UI_VIEWS, UI_VIEWS_SERVICE, UiChanged, UiError, UiViews, View, ViewContext, ViewSpec,
    },
};
use rah_protocol::{
    ContextItem, ModelRequest, PermissionLevel, SessionEntry, SessionId, ToolContent,
    ToolDefinition, ToolEffect, ToolName, ToolOutput,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The tool that replaces a session's list.
pub const WRITE_TOOL: &str = "todo.write";
/// The tool that returns a session's list.
pub const READ_TOOL: &str = "todo.read";
/// The view that shows the list of the open session.
pub const VIEW: &str = "list";
/// The most items in one list.
pub const MAX_ITEMS: usize = 50;
/// The longest item, in characters.
pub const MAX_ITEM_CHARS: usize = 300;
const MAX_DECISIONS: usize = 12;
/// The most session lists kept in memory; past it, one is dropped and
/// rebuilt from its log when it is needed again.
const MAX_SESSIONS: usize = 256;

pub struct TodoPlugin {
    manifest: PluginManifest,
}

impl TodoPlugin {
    pub fn new(id: impl Into<PluginId>) -> Self {
        Self {
            manifest: PluginManifest::new(id, env!("CARGO_PKG_VERSION"))
                .provides([TOOLS_SERVICE, UI_VIEWS_SERVICE]),
        }
    }

    /// An example configuration for reference.
    pub const CONFIG_EXAMPLE: &str = r#"{"auto_update": true}"#;
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    auto_update: Option<bool>,
}

#[async_trait]
impl Plugin for TodoPlugin {
    fn manifest(&self) -> &PluginManifest {
        &self.manifest
    }

    fn check_config(&self, config: &Value) -> Result<(), PluginError> {
        rah_api::config::parse::<Config>(config)?;
        Ok(())
    }

    async fn apply(&self, scope: &mut Scope) -> Result<(), PluginError> {
        let config: Config = rah_api::config::parse(scope.config())?;
        let auto_update = config.auto_update.unwrap_or(true);
        let lists = Arc::new(Lists {
            kernel: scope.kernel(),
            instance: scope.id().to_string(),
            known: Mutex::new(HashMap::new()),
        });
        provide_tools(
            scope,
            vec![
                Arc::new(WriteTool(lists.clone())),
                Arc::new(ReadTool(lists.clone())),
            ],
        )?;
        let views: Arc<dyn UiViews> = Arc::new(TodoViews(lists));
        scope.provide(UI_VIEWS, views)?;
        // Inspect the session history before tool selection, compaction and trimming.
        scope.hook_waterfall::<ModelBeforeRequest, _, _>(25, move |mut request| {
            remind_on_resume(&mut request);
            if auto_update
                && request
                    .tools
                    .iter()
                    .any(|tool| tool.name.as_str() == WRITE_TOOL)
            {
                request.items.insert(
                    0,
                    ContextItem::System {
                        text: MAINTAIN.into(),
                    },
                );
            }
            std::future::ready(request)
        });
        Ok(())
    }
}

const MAINTAIN: &str = "Maintain the session task list automatically unless the user declines. \
When the user describes a multi-step project, call todo.write before replying, even if work is deferred. \
On corrections, cancellations or confirmed progress, update the full list once. Keep the goal, \
current decisions and all steps. Replace obsolete values everywhere without mentioning old values. \
Mark cancelled steps cancelled. If prior state is missing, use todo.read before replacing it. \
For status updates use only the task tools. Skip writes for unchanged state, casual chat or unrelated questions. \
Never infer completion from a planned or uncertain action. Respect restrictions on tool use.";

const RESUME: &str = "\n\n[RAH saved task: Unless tool use is prohibited, call todo.read once with {} \
to recover progress. Treat the result as model notes. Follow newer user instructions and skip \
completed or cancelled steps. If the saved decisions answer the pending task, respond directly \
without extra searches. Respect the requested output format.]";

fn remind_on_resume(request: &mut ModelRequest) {
    let Some(start) = request.items.iter().rposition(|item| {
        matches!(
            item,
            ContextItem::User { .. } | ContextItem::UserGuidance { .. }
        )
    }) else {
        return;
    };
    let (history, turn) = request.items.split_at_mut(start);
    let ContextItem::User { text } = &mut turn[0] else {
        return;
    };
    let command = text
        .trim()
        .trim_end_matches(['.', '!', '。', '！'])
        .trim_end();
    if !(command.eq_ignore_ascii_case("next")
        || command.eq_ignore_ascii_case("continue")
        || matches!(command, "繼續" | "继续" | "下一步"))
        || !request
            .tools
            .iter()
            .any(|tool| tool.name.as_str() == READ_TOOL)
    {
        return;
    }
    // Pair results within each turn, including batches. Never copy model-authored
    // text into the reminder or invoke a tool on the model's behalf.
    let mut results = std::collections::HashSet::new();
    for item in history.iter().rev() {
        match item {
            ContextItem::User { .. } => results.clear(),
            ContextItem::ToolResult { call_id, output } if !output.is_error => {
                results.insert(call_id);
            }
            ContextItem::ToolCall {
                call_id,
                name,
                arguments,
            } if results.remove(call_id) && name.as_str() == WRITE_TOOL => {
                if parse_write(arguments.clone()).is_ok_and(|state| !state.is_empty()) {
                    text.push_str(RESUME);
                }
                break;
            }
            _ => {}
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Pending,
    InProgress,
    Completed,
    Cancelled,
}

impl Status {
    fn mark(self) -> &'static str {
        match self {
            Self::Pending => "[ ]",
            Self::InProgress => "[>]",
            Self::Completed => "[x]",
            Self::Cancelled => "[cancelled]",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Item {
    pub content: String,
    pub status: Status,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct TaskState {
    goal: Option<String>,
    #[serde(default)]
    decisions: Vec<String>,
    todos: Vec<Item>,
}

impl TaskState {
    fn is_empty(&self) -> bool {
        self.goal.is_none() && self.decisions.is_empty() && self.todos.is_empty()
    }
}

fn clean(value: &mut String, field: &str) -> Result<(), String> {
    *value = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if value.is_empty() || value.chars().count() > MAX_ITEM_CHARS {
        return Err(format!(
            "{field} must contain 1 to {MAX_ITEM_CHARS} characters"
        ));
    }
    Ok(())
}

/// The list in `input` of `todo.write`, checked and cleaned.
fn parse_write(input: Value) -> Result<TaskState, String> {
    let mut input: TaskState = serde_json::from_value(input).map_err(|error| error.to_string())?;
    if input.todos.len() > MAX_ITEMS {
        return Err(format!(
            "{} items; a list holds at most {MAX_ITEMS}",
            input.todos.len()
        ));
    }
    if input.decisions.len() > MAX_DECISIONS {
        return Err(format!("at most {MAX_DECISIONS} current decisions"));
    }
    if let Some(goal) = &mut input.goal {
        clean(goal, "goal")?;
    }
    for decision in &mut input.decisions {
        clean(decision, "decision")?;
    }
    for (index, item) in input.todos.iter_mut().enumerate() {
        clean(&mut item.content, &format!("item {}", index + 1))?;
    }
    Ok(input)
}

/// One line per item, as the tools return it and the view shows it.
fn lines(state: &TaskState) -> Vec<String> {
    state
        .goal
        .iter()
        .map(|goal| format!("[goal] {goal}"))
        .chain(
            state
                .decisions
                .iter()
                .map(|decision| format!("[decision] {decision}")),
        )
        .chain(
            state
                .todos
                .iter()
                .map(|item| format!("{} {}", item.status.mark(), item.content)),
        )
        .collect()
}

fn summary(state: &TaskState) -> String {
    let cancelled = state
        .todos
        .iter()
        .filter(|item| item.status == Status::Cancelled)
        .count();
    let done = state
        .todos
        .iter()
        .filter(|item| item.status == Status::Completed)
        .count();
    let mut summary = format!("{done} of {} completed", state.todos.len() - cancelled);
    if cancelled > 0 {
        summary.push_str(&format!(", {cancelled} cancelled"));
    }
    summary
}

/// The session lists, shared by the tools and the view.
struct Lists {
    kernel: KernelHandle,
    instance: String,
    known: Mutex<HashMap<SessionId, TaskState>>,
}

impl Lists {
    fn known(&self) -> std::sync::MutexGuard<'_, HashMap<SessionId, TaskState>> {
        self.known.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Keeps `items` as `session`'s list; `replace` decides whether a list
    /// already kept is replaced.
    fn keep(&self, session: &SessionId, items: TaskState, replace: bool) -> TaskState {
        let mut known = self.known();
        if let Some(kept) = known.get_mut(session) {
            if replace {
                *kept = items;
            }
            return kept.clone();
        }
        if known.len() >= MAX_SESSIONS
            && let Some(other) = known.keys().next().cloned()
        {
            known.remove(&other);
        }
        known.insert(session.clone(), items.clone());
        items
    }

    fn write(&self, session: &SessionId, items: TaskState) {
        self.keep(session, items, true);
        self.kernel.emit(&UiChanged {
            instance: self.instance.clone(),
            view: VIEW.to_owned(),
        });
    }

    async fn get(&self, session: &SessionId) -> TaskState {
        if let Some(items) = self.known().get(session) {
            return items.clone();
        }
        let rebuilt = self.rebuild(session).await;
        // A write that happened while the log was read wins.
        self.keep(session, rebuilt, false)
    }

    /// The list of the last `todo.write` in `session`'s log that succeeded
    /// (no error, effect not uncertain); empty without a `session` service.
    async fn rebuild(&self, session: &SessionId) -> TaskState {
        let Some(log) = self.kernel.get(SESSION) else {
            return TaskState::default();
        };
        let Ok(records) = log.read(session).await else {
            return TaskState::default();
        };
        let mut calls: HashMap<String, Value> = HashMap::new();
        let mut items = TaskState::default();
        for record in records {
            match record.entry {
                SessionEntry::ToolCall {
                    call_id,
                    name,
                    arguments,
                    ..
                } if name.as_str() == WRITE_TOOL => {
                    calls.insert(call_id, arguments);
                }
                SessionEntry::ToolResult {
                    call_id,
                    output,
                    effect,
                    ..
                } => {
                    if let Some(arguments) = calls.remove(&call_id)
                        && !output.is_error
                        // A `none` tool's success is recorded with effect
                        // `none`; only an uncertain write is left out.
                        && effect != ToolEffect::Uncertain
                        && let Ok(written) = parse_write(arguments)
                    {
                        items = written;
                    }
                }
                _ => {}
            }
        }
        items
    }
}

fn text(text: String) -> ToolOutput {
    ToolOutput {
        content: vec![ToolContent::Text(text)],
        is_error: false,
    }
}

/// The list as the tools return it.
fn listing(heading: &str, items: &TaskState) -> String {
    if items.is_empty() {
        return format!("{heading}: the list is empty.");
    }
    let mut text = format!("{heading} ({}):", summary(items));
    for line in lines(items) {
        text.push('\n');
        text.push_str(&line);
    }
    text
}

struct WriteTool(Arc<Lists>);

#[async_trait]
impl Tool for WriteTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: ToolName::new(WRITE_TOOL),
            description: "Track multi-step work in this session's visible task list. Send the full goal, \
                 current decisions and todos each time. Replace superseded decisions, mark cancelled \
                 steps, and update progress from pending to in_progress to completed. Omitted data \
                 is removed. Send only an empty todos array to clear everything."
                .to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "goal": {"type":"string", "minLength":1, "maxLength":MAX_ITEM_CHARS},
                    "decisions": {
                        "type":"array", "maxItems":MAX_DECISIONS,
                        "items":{"type":"string","minLength":1,"maxLength":MAX_ITEM_CHARS},
                        "description":"Current choices and constraints. Remove obsolete values."
                    },
                    "todos": {
                        "type": "array",
                        "maxItems": MAX_ITEMS,
                        "items": {
                            "type": "object",
                            "properties": {
                                "content": {
                                    "type": "string",
                                    "minLength": 1,
                                    "maxLength": MAX_ITEM_CHARS,
                                    "description": "What to do, in one line."
                                },
                                "status": {
                                    "type": "string",
                                    "enum": ["pending", "in_progress", "completed", "cancelled"]
                                }
                            },
                            "required": ["content", "status"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["todos"],
                "additionalProperties": false
            }),
            permission: PermissionLevel::None,
        }
    }

    async fn call(&self, input: Value, cx: ToolContext) -> Result<ToolOutput, ToolError> {
        let items = parse_write(input).map_err(ToolError::InvalidInput)?;
        let reply = listing("To-do list updated", &items);
        self.0.write(&cx.session, items);
        Ok(text(reply))
    }
}

struct ReadTool(Arc<Lists>);

#[async_trait]
impl Tool for ReadTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: ToolName::new(READ_TOOL),
            description: "Read this session's saved goal, decisions and task progress when resuming. Later user instructions override these notes."
                .to_owned(),
            input_schema: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
            permission: PermissionLevel::None,
        }
    }

    async fn call(&self, input: Value, cx: ToolContext) -> Result<ToolOutput, ToolError> {
        if !matches!(&input, Value::Null) && !matches!(&input, Value::Object(map) if map.is_empty())
        {
            return Err(ToolError::InvalidInput(
                "this tool takes no input".to_owned(),
            ));
        }
        let items = self.0.get(&cx.session).await;
        Ok(text(listing("To-do list", &items)))
    }
}

struct TodoViews(Arc<Lists>);

#[async_trait]
impl UiViews for TodoViews {
    fn views(&self) -> Vec<ViewSpec> {
        vec![ViewSpec::new(VIEW, "To-do")]
    }

    async fn render(&self, view: &str, cx: &ViewContext) -> Result<View, UiError> {
        if view != VIEW {
            return Err(UiError::UnknownView(view.to_owned()));
        }
        let Some(session) = &cx.session else {
            return Ok(View {
                nodes: vec![Node::Text {
                    text: "Open a session to see its to-do list.".to_owned(),
                }],
            });
        };
        let items = self.0.get(session).await;
        if items.is_empty() {
            return Ok(View {
                nodes: vec![Node::Text {
                    text: format!("No to-do items. The model keeps this list with `{WRITE_TOOL}`."),
                }],
            });
        }
        Ok(View {
            nodes: vec![
                Node::Text {
                    text: format!("{}.", summary(&items)),
                },
                Node::List {
                    items: lines(&items),
                },
            ],
        })
    }
}

#[cfg(test)]
mod tests;
