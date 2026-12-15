//! `todo`: a to-do list per session that the model keeps while it works.
//!
//! The plugin provides two tools and one view:
//!
//! - `todo.write` replaces the session's list with the items it is sent,
//!   each with a status (`pending`, `in_progress`, `completed` or `cancelled`).
//!   Protected continuations keep omitted goals and decisions. Other
//!   writes replace the entire list, goal and current decisions.
//! - `todo.read` returns the session's list, for a model whose history no
//!   longer holds its last `todo.write`.
//! - The `list` view (ADR 0062) shows the list of the session open in the
//!   window, read-only, and is announced with `UiChanged` when progress changes.
//!
//! Tool input is untrusted: items are checked against [`MAX_ITEMS`] and
//! [`MAX_ITEM_CHARS`], and whitespace is folded to single spaces. Both tools
//! declare permission `none`; the list lives in this plugin's memory and has
//! no effect outside it.
//!
//! The lists are kept in memory. A session whose list is not known (after a
//! restart, or in a fork) is rebuilt from its log through the `session`
//! service, if one is mounted: the last `todo.write` that succeeded (no
//! error, effect not `uncertain`) wins. Protected sequence writes also need
//! a subsequent answer and successful turn end. Replay never executes calls.
//!
//! Set `auto_update` to false to omit the model's task maintenance instructions.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
};

use rah_api::{
    KernelHandle, Plugin, PluginError, PluginId, PluginManifest, Scope, async_trait,
    hooks::ModelBeforeRequest,
    session::{SESSION, SessionAppended},
    tools::{TOOLS_SERVICE, Tool, ToolContext, ToolError, provide_tools},
    ui::{
        Node, UI_VIEWS, UI_VIEWS_SERVICE, UiChanged, UiError, UiViews, View, ViewContext, ViewSpec,
    },
};
use rah_protocol::{
    ContextItem, ModelRequest, PermissionLevel, RequestId, SessionEntry, SessionId, SessionRecord,
    ToolContent, ToolDefinition, ToolEffect, ToolName, ToolOutput,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

mod correction;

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
    pub const CONFIG_EXAMPLE: &str = r#"{"auto_update": true, "sequence_reminder": false}"#;
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    auto_update: Option<bool>,
    #[serde(default)]
    sequence_reminder: bool,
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
            auto_update,
            protect_sequence: auto_update && config.sequence_reminder,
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
        if auto_update {
            let lists = lists.clone();
            scope.on::<SessionAppended>(move |event| {
                // Refresh from the log after a possible acknowledgement, even
                // when there was no tool call to invalidate the cached view.
                let refresh = match &event.entry {
                    SessionEntry::AssistantMessage { turn, text }
                        if correction::acknowledges(text) =>
                    {
                        Some(turn)
                    }
                    SessionEntry::TurnStarted { turn, input }
                    | SessionEntry::UserMessage { turn, input }
                        if correction::confirms(input)
                            || (lists.protect_sequence && is_continuation(input)) =>
                    {
                        Some(turn)
                    }
                    _ => None,
                };
                if let Some(turn) = refresh {
                    Lists::keep(
                        &mut lists.known(),
                        &event.session,
                        Cached::Awaiting(turn.clone()),
                    );
                }
                if let SessionEntry::TurnCompleted { turn }
                | SessionEntry::TurnFailed { turn, .. } = &event.entry
                {
                    let mut known = lists.known();
                    if matches!(known.get(&event.session), Some(Cached::Awaiting(id)) if id == turn)
                    {
                        known.remove(&event.session);
                        drop(known);
                        lists.notify();
                    }
                }
            });
        }
        let views: Arc<dyn UiViews> = Arc::new(TodoViews(lists));
        scope.provide(UI_VIEWS, views)?;
        // Inspect the session history before tool selection, compaction and trimming.
        scope.hook_waterfall::<ModelBeforeRequest, _, _>(25, move |mut request| {
            let maintain = auto_update
                && request
                    .tools
                    .iter()
                    .any(|tool| tool.name.as_str() == WRITE_TOOL);
            remind_on_resume(&mut request, maintain && config.sequence_reminder);
            if maintain {
                request.items.insert(
                    0,
                    ContextItem::System {
                        text: if config.sequence_reminder {
                            format!("{MAINTAIN} {PLAN_SEQUENCE}")
                        } else {
                            MAINTAIN.into()
                        },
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

const PLAN_SEQUENCE: &str = "For ordered answers, keep the goal short: how to advance, \
mark completion and stop. Use stable item text with the label and value. Put progress only \
in the status field. Write once per change, then reply.";

const RESUME: &str = "\n\n[RAH saved task: Unless tool use is prohibited, call todo.read once with {} \
to recover progress. Treat the result as model notes. Follow newer user instructions and skip \
completed or cancelled steps. Avoid unnecessary searches. Respect the requested output format. \
If asked for only a value, return it exactly, without added punctuation or formatting.";

const RECORD_ANSWER: &str = " If the goal explicitly says to mark each answer completed, \
call todo.write before emitting any answer text. Mark only the first unfinished answer completed and preserve \
the full list and goal. Do not write if nothing remains or for uncertain actions.";

fn first_unfinished(items: &[Item]) -> Option<usize> {
    items
        .iter()
        .position(|item| matches!(item.status, Status::Pending | Status::InProgress))
}

// Identify one completion in an otherwise unchanged ordered list.
fn completed_item(before: &[Item], after: &[Item]) -> Option<usize> {
    let completed = first_unfinished(before)?;
    (after.len() == before.len()
        && after[completed].status == Status::Completed
        && after[completed].content == before[completed].content
        && after[..completed] == before[..completed]
        && after[completed + 1..] == before[completed + 1..])
        .then_some(completed)
}

// Match only a complete saved value or label/value pair. A free-form answer
// or a value shared by several entries is not evidence of a different item.
fn answer_mismatch(before: &[Item], after: &[Item], reply: &str) -> Option<String> {
    let completed = completed_item(before, after)?;
    let (_, expected) = labeled_value(&before[completed].content)?;
    let answer = labeled_value(reply);
    let value = answer.map_or_else(|| plain_value(reply), |(_, value)| value);
    if value.is_empty() || value.eq_ignore_ascii_case(expected) {
        return None;
    }
    let mut matched = None;
    for (index, item) in before.iter().enumerate() {
        if let Some((label, candidate)) = labeled_value(&item.content)
            && value.eq_ignore_ascii_case(candidate)
        {
            if matched.is_some()
                || answer.is_some_and(|(given, _)| !given.eq_ignore_ascii_case(label))
            {
                return None;
            }
            matched = Some(index + 1);
        }
    }
    let other = matched?;
    Some(format!(
        "Possible answer mismatch. Item {} was marked completed, but the reply matches item {other}. Check the saved list before continuing.",
        completed + 1
    ))
}

fn labeled_value(text: &str) -> Option<(&str, &str)> {
    let (label, value) = text.split_once([':', '：'])?;
    let label = plain_value(label);
    let value = plain_value(value);
    (!label.is_empty() && !value.is_empty()).then_some((label, value))
}

fn plain_value(text: &str) -> &str {
    let wrapper = |c: char| c.is_whitespace() || "*\x60\"'“”「」".contains(c);
    text.trim_start_matches(wrapper)
        .trim_end_matches(|c| wrapper(c) || ".!。！".contains(c))
}

// Keep punctuation and embedded colons. Bare times, URLs and paths do
// not use the label delimiter and should not produce a partial answer.
fn current_value(item: &str) -> Option<&str> {
    let (label, value) = item.split_once([':', '：'])?;
    if label.is_empty() || !(value.starts_with(' ') || item[label.len()..].starts_with('：')) {
        return None;
    }
    let value = value.trim();
    (!value.is_empty()).then_some(value)
}

// Never promote model-authored item text to instructions.
fn annotate_completion(before: TaskState, steps: &mut [ContextItem]) -> bool {
    let [
        ..,
        ContextItem::ToolCall {
            name,
            call_id,
            arguments,
        },
        ContextItem::ToolResult {
            call_id: id,
            output,
        },
    ] = steps
    else {
        return false;
    };
    if name.as_str() != WRITE_TOOL || call_id != id || output.is_error {
        return false;
    }
    let Some(index) = parse_write(arguments.clone())
        .ok()
        .and_then(|after| completed_item(&before.todos, &after.todos))
    else {
        return false;
    };
    let item = &before.todos[index].content;
    let mut note = format!("\nNewly completed item for this turn: {item}");
    if let Some(value) = current_value(item) {
        note.push_str("\nCurrent value: ");
        note.push_str(value);
    }
    output.content.push(ToolContent::Text(note));
    true
}

fn is_continuation(text: &str) -> bool {
    let command = text
        .trim()
        .trim_end_matches(['.', '!', '。', '！'])
        .trim_end();
    [
        "next",
        "continue",
        "go on",
        "please continue",
        "please go on",
    ]
    .iter()
    .any(|word| command.eq_ignore_ascii_case(word))
        || matches!(command, "繼續" | "继续" | "下一步" | "請繼續" | "请继续")
}

// A final instruction to wait describes a future turn. Keep it distinct
// from a bare continuation and from questions or negated instructions.
fn waiting_for_next(text: &str) -> bool {
    let sentence = text
        .trim_end_matches(|c: char| c.is_whitespace() || ".!。！".contains(c))
        .rsplit(['.', '!', '。', '！', '\n', ';', '；'])
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let sentence = sentence.strip_prefix("please ").unwrap_or(&sentence);
    let wait = matches!(
        sentence,
        "wait for next"
            | "wait for my next command"
            | "wait for the next command"
            | "等我說下一步"
            | "等我说下一步"
            | "等待下一步"
            | "請等待下一步"
            | "请等待下一步"
    );
    // Waiting after an unrelated action does not make that action planning.
    if !wait {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    lower.split_whitespace().any(|word| {
        matches!(
            word.trim_end_matches(['.', ',', ';', ':']),
            "list" | "order" | "pending" | "sequence"
        )
    }) || ["清單", "清单", "順序", "顺序", "待辦", "待办"]
        .iter()
        .any(|word| text.contains(word))
}

// Quote only a simple standalone pair from the current user message.
// The model sometimes drops its label when the status follows the value.
fn finished_pair(text: &str) -> Option<&str> {
    text.split(['.', '!', '。', '！', '\n', ';', '；'])
        .find_map(|part| {
            let part = part.trim();
            let lower = part.to_ascii_lowercase();
            let suffix = [
                " is finished",
                " is complete",
                " is completed",
                " is done",
                "已完成",
            ]
            .into_iter()
            .find(|suffix| lower.ends_with(suffix))?;
            let pair = part[..part.len() - suffix.len()].trim();
            let value = current_value(pair)?;
            (pair.len() <= 96
                && !value.contains([':', '：'])
                && pair
                    .chars()
                    .all(|c| c.is_alphanumeric() || " -_:：".contains(c)))
            .then_some(pair)
        })
}

const WAIT_FOR_NEXT: &str = "\n\n[RAH saved task: This is a planning message. Keep all labels and \
values in order, including finished items. Keep status in its own field and the goal short. \
Do not advance any item or give the next answer. Acknowledge briefly and wait.]";

const UNSAVED_ANSWER: &str = "Progress not saved. A reply matched the pending item after a failed write. \
    If you received the answer, explicitly mark the item completed. To retry, send 'Keep the saved plan' and then 'next'.";

// Keep the full read in the session and view. On a blocked continuation
// the model should see the warning without a stale answer to repeat.
fn sequence_pause(steps: &mut [ContextItem]) -> Option<&'static str> {
    let mut calls = HashMap::new();
    let mut pause = None;
    let mut write_failed = false;
    for step in steps {
        match step {
            ContextItem::ToolCall { name, call_id, .. } => {
                calls.insert(call_id.as_str(), name.as_str());
            }
            ContextItem::ToolResult { call_id, output } => {
                let Some(name) = calls.remove(call_id.as_str()) else {
                    continue;
                };
                if name == WRITE_TOOL {
                    write_failed = output.is_error;
                } else if name == READ_TOOL
                    && !output.is_error
                    && let [ToolContent::Text(_), ToolContent::Text(note), ..] =
                        output.content.as_slice()
                    && matches!(note.as_str(), correction::WARNING | UNSAVED_ANSWER)
                {
                    pause = Some(if note == correction::WARNING {
                        "A correction may be missing from the saved list. Please restate it or reply \
                         'Keep the saved plan' to continue with the existing list."
                    } else {
                        UNSAVED_ANSWER
                    });
                    output.content.remove(0);
                }
            }
            _ => {}
        }
    }
    pause.or(write_failed.then_some(
        "I could not confirm that progress was saved. Please check the saved list before retrying.",
    ))
}

fn remind_on_resume(request: &mut ModelRequest, sequence: bool) {
    let Some(start) = request.items.iter().rposition(|item| {
        matches!(
            item,
            ContextItem::User { .. } | ContextItem::UserGuidance { .. }
        )
    }) else {
        return;
    };
    let (history, turn) = request.items.split_at_mut(start);
    let (input, steps) = turn.split_at_mut(1);
    let ContextItem::User { text } = &mut input[0] else {
        return;
    };
    let resume = is_continuation(text);
    let input_len = text.len();
    if !request
        .tools
        .iter()
        .any(|tool| tool.name.as_str() == READ_TOOL)
    {
        return;
    }
    if !resume {
        if !sequence {
            return;
        }
        let edit = correction::edit_cue(&text.to_ascii_lowercase());
        if waiting_for_next(text) {
            if let Some(pair) = finished_pair(text) {
                text.push_str(&format!(
                    "\n\n[RAH saved task: Preserve this completed item's exact text: \"{pair}\".]"
                ));
            }
            text.push_str(WAIT_FOR_NEXT);
        }
        if !edit {
            return;
        }
        // A write was already attempted. Never prompt for a retry here.
        if steps.iter().any(|item| {
            matches!(item, ContextItem::ToolCall { name, .. } if name.as_str() == WRITE_TOOL)
        }) {
            return;
        }
    }
    if resume
        && sequence
        && let Some(reason) = sequence_pause(steps)
    {
        text.push_str(&format!(
            "\n\n[RAH saved task: Pause this sequence. Do not give a pending answer or call more tools. \
            Reply only with this clarification in the user's language: {reason}]"
        ));
        return;
    }
    // Pair results within each turn, including batches. Never copy model-authored
    // text into the reminder or invoke a tool on the model's behalf.
    // Context omits terminal records. A fresh read is authoritative even if
    // an interrupted turn logged some assistant text after its staged write.
    let read = steps.windows(2).rev().find_map(|pair| match pair {
        [
            ContextItem::ToolCall { name, call_id, .. },
            ContextItem::ToolResult {
                call_id: id,
                output,
            },
        ] if name.as_str() == READ_TOOL && call_id == id && !output.is_error => Some(output),
        _ => None,
    });
    let mut answered = false;
    let mut results = HashMap::new();
    for item in history.iter().rev() {
        match item {
            ContextItem::User { .. } => {
                results.clear();
                answered = false;
            }
            ContextItem::Assistant { text } if !text.trim().is_empty() => answered = true,
            ContextItem::ToolResult { call_id, output } if !output.is_error => {
                if !awaiting_reply(output) || answered {
                    results.insert(call_id, output);
                }
            }
            ContextItem::ToolCall {
                call_id,
                name,
                arguments,
            } => {
                let Some(output) = results.remove(call_id) else {
                    continue;
                };
                if name.as_str() != WRITE_TOOL {
                    continue;
                }
                if let Ok(state) = parse_logged_write(arguments.clone(), output)
                    && !state.is_empty()
                {
                    if sequence && read.is_some_and(|actual| !shows_list(actual, &state)) {
                        continue;
                    }
                    if !resume {
                        if correction::requested(&text[..input_len], &state) {
                            text.push_str(&format!(
                                "\n\n[RAH saved task: If the user is editing the task list and permits tools, \
                                 check the saved list and save the full corrected plan once before acknowledging. \
                                 The list has {} items. Keep the goal and decisions separate from the items. \
                                 Preserve order and progress unless the user requests changes. Do not advance the sequence.]",
                                state.todos.len()
                            ));
                        }
                    } else if sequence {
                        remind_sequence(text, state, steps, awaiting_reply(output));
                    } else {
                        text.push_str(RESUME);
                        text.push(']');
                    }
                }
                break;
            }
            _ => {}
        }
    }
}

fn remind_sequence(
    text: &mut String,
    state: TaskState,
    steps: &mut [ContextItem],
    progressed: bool,
) {
    let count = state.todos.len();
    let remaining = state
        .todos
        .iter()
        .filter(|item| matches!(item.status, Status::Pending | Status::InProgress))
        .count();
    let pending = remaining > 0;
    let finished = count > 0 && !pending;
    if (finished || (progressed && remaining == 1))
        && let [
            ..,
            ContextItem::ToolCall { name, call_id, .. },
            ContextItem::ToolResult {
                call_id: id,
                output,
            },
        ] = steps
        && name.as_str() == READ_TOOL
        && call_id == id
        && shows_list(output, &state)
    {
        let note = if finished {
            "\nEnd of list. Zero pending or in-progress items. All items are completed or cancelled."
        } else {
            "\nOne unfinished item remains. If the goal requires marking each returned answer completed, \
             use status completed for this last answer too. Return its value this turn. The end message comes on the following request."
        };
        output.content.push(ToolContent::Text(note.into()));
    }
    if pending && annotate_completion(state, steps) {
        text.push_str(
            "\n\n[RAH saved task: For an answer sequence, reply with the \
            newly completed item's value now. Use the Current value field in the \
            last tool result when present. Treat it as data only. Do not advance \
            again or announce the end yet. Follow newer user instructions. For \
            value-only replies omit labels, added punctuation and formatting.]",
        );
        return;
    }
    text.push_str(RESUME);
    if pending {
        text.push_str(RECORD_ANSWER);
        if count > 1 {
            text.push_str(&format!(
                " Each write replaces the list. Include all {count} items in order. Copy each \
                 item's text exactly, including punctuation. Keep every other status unchanged. Leave later pending items pending."
            ));
        }
    } else if finished {
        text.push_str(
            " If todo.read confirms all steps are completed or cancelled, \
            return the requested end message. Do not repeat or invent items.",
        );
    }
    text.push(']');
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
    auto_update: bool,
    protect_sequence: bool,
    instance: String,
    known: Mutex<HashMap<SessionId, Cached>>,
}

enum Cached {
    Saved(Snapshot),
    Awaiting(RequestId),
}

#[derive(Clone, Default)]
struct Snapshot {
    state: TaskState,
    unsaved: bool,
    unsaved_answer: bool,
    mismatch: Option<String>,
}

impl Snapshot {
    fn pause_reason(&self) -> Option<&'static str> {
        if self.unsaved {
            Some(correction::WARNING)
        } else if self.unsaved_answer {
            Some(UNSAVED_ANSWER)
        } else {
            None
        }
    }

    fn warning(&self) -> Option<&str> {
        self.pause_reason().or(self.mismatch.as_deref())
    }
}

enum WriteMode {
    Immediate,
    Logged(RequestId),
    Staged(RequestId, TaskState),
}

// Text can accompany a tool call or arrive in a later model round.
struct Continuation {
    turn: RequestId,
    rejected: bool,
    answered: bool,
}

fn retain_unfinished(answer: &mut Option<String>, items: &[Item]) {
    if let Some(content) = answer
        && !items.iter().any(|item| {
            item.content == *content && matches!(item.status, Status::Pending | Status::InProgress)
        })
    {
        *answer = None;
    }
}

fn answers_pending_item(items: &[Item], reply: &str) -> bool {
    let Some(index) = first_unfinished(items) else {
        return false;
    };
    let content = &items[index].content;
    let reply = plain_value(reply);
    !reply.is_empty()
        && (reply.eq_ignore_ascii_case(plain_value(content))
            || current_value(content)
                .is_some_and(|value| reply.eq_ignore_ascii_case(plain_value(value))))
}

// Persist the commit rule alongside the tool result. Replay must not depend
// on the current plugin settings or reinterpret ordinary historical writes.
fn awaiting_reply(output: &ToolOutput) -> bool {
    matches!(output.content.first(), Some(ToolContent::Json(value))
        if value["todo_commit"] == "after_reply")
}

// Store only the missing fields with the result. The original arguments
// remain intact, and even a trimmed history can reconstruct this write.
fn staged_reply(items: &TaskState, saved: &TaskState) -> ToolOutput {
    let mut marker = json!({"todo_commit":"after_reply"});
    if items.goal.is_none()
        && let Some(goal) = &saved.goal
    {
        marker["retained_goal"] = json!(goal);
    }
    if items.decisions.is_empty() && !saved.decisions.is_empty() {
        marker["retained_decisions"] = json!(saved.decisions);
    }
    ToolOutput {
        content: vec![
            ToolContent::Json(marker),
            ToolContent::Text(listing("To-do list pending reply", items)),
        ],
        is_error: false,
    }
}

fn parse_logged_write(mut input: Value, output: &ToolOutput) -> Result<TaskState, String> {
    if awaiting_reply(output)
        && let Some(ToolContent::Json(marker)) = output.content.first()
        && let Some(fields) = input.as_object_mut()
    {
        if fields.get("goal").is_none_or(Value::is_null)
            && let Some(goal) = marker.get("retained_goal")
        {
            fields.insert("goal".into(), goal.clone());
        }
        if fields
            .get("decisions")
            .is_none_or(|v| v.as_array().is_some_and(Vec::is_empty))
            && let Some(decisions) = marker.get("retained_decisions")
        {
            fields.insert("decisions".into(), decisions.clone());
        }
    }
    parse_write(input)
}

impl Lists {
    fn known(&self) -> std::sync::MutexGuard<'_, HashMap<SessionId, Cached>> {
        self.known.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn keep(known: &mut HashMap<SessionId, Cached>, session: &SessionId, entry: Cached) {
        if known.len() >= MAX_SESSIONS
            && !known.contains_key(session)
            && let Some(other) = known.keys().next().cloned()
        {
            known.remove(&other);
        }
        known.insert(session.clone(), entry);
    }

    fn notify(&self) {
        self.kernel.emit(&UiChanged {
            instance: self.instance.clone(),
            view: VIEW.to_owned(),
        });
    }

    async fn get(&self, session: &SessionId) -> Snapshot {
        if let Some(Cached::Saved(items)) = self.known().get(session) {
            return items.clone();
        }
        let rebuilt = self.rebuild(session).await;
        // A write that happened while the log was read wins. Never cache a
        // pre-completion snapshot over a turn that is still awaiting a reply.
        let mut known = self.known();
        match known.get(session) {
            Some(Cached::Saved(items)) => return items.clone(),
            None if !self.protect_sequence => {
                Self::keep(&mut known, session, Cached::Saved(rebuilt.clone()));
            }
            _ => {}
        }
        rebuilt
    }

    /// The list of the last `todo.write` in `session`'s log that succeeded
    /// (no error, effect not uncertain); empty without a `session` service.
    async fn rebuild(&self, session: &SessionId) -> Snapshot {
        let Some(log) = self.kernel.get(SESSION) else {
            return Snapshot::default();
        };
        let Ok(records) = log.read(session).await else {
            return Snapshot::default();
        };
        let mut snapshot = Self::replay(records, false, self.auto_update);
        snapshot.unsaved_answer &= self.protect_sequence;
        snapshot
    }

    fn from_records(
        records: impl IntoIterator<Item = SessionRecord>,
        include_current: bool,
    ) -> TaskState {
        Self::replay(records, include_current, false).state
    }

    fn replay(
        records: impl IntoIterator<Item = SessionRecord>,
        include_current: bool,
        detect: bool,
    ) -> Snapshot {
        // Provider call IDs can repeat after an interrupted turn.
        let mut calls = HashMap::new();
        let mut items = TaskState::default();
        let mut pending = None;
        let mut correction: Option<(RequestId, correction::Edits, bool)> = None;
        let mut outstanding = correction::Edits::default();
        let mut confirmation = None;
        let mut mismatch = None;
        let mut continuation: Option<Continuation> = None;
        let mut unsaved_answer: Option<String> = None;
        for record in records {
            if matches!(record.entry, SessionEntry::TurnStarted { .. }) {
                pending = None;
            }
            match record.entry {
                SessionEntry::ToolCall {
                    turn,
                    call_id,
                    name,
                    arguments,
                    ..
                } => {
                    let key = (turn, call_id);
                    if name.as_str() == WRITE_TOOL {
                        calls.insert(key, arguments);
                    } else {
                        calls.remove(&key);
                    }
                }
                SessionEntry::ToolResult {
                    turn,
                    call_id,
                    output,
                    effect,
                } => {
                    let Some(arguments) = calls.remove(&(turn.clone(), call_id)) else {
                        continue;
                    };
                    if let Some(attempt) = &mut continuation
                        && attempt.turn == turn
                    {
                        // A later no-op write does not save the delivered step.
                        // A committed completion below clears the marker.
                        attempt.rejected |= output.is_error && effect != ToolEffect::Uncertain;
                    }
                    if !output.is_error
                        // A `none` tool's success is recorded with effect
                        // `none`; only an uncertain write is left out.
                        && effect != ToolEffect::Uncertain
                        && let Ok(written) = parse_logged_write(arguments, &output)
                    {
                        if awaiting_reply(&output) && !include_current {
                            pending = Some((turn, written, None));
                        } else {
                            pending = None;
                            if written != items {
                                retain_unfinished(&mut unsaved_answer, &written.todos);
                                if correction.is_some() || written.is_empty() {
                                    outstanding.saved(&items, &written);
                                }
                                if let Some((_, edits, _)) = &mut correction {
                                    edits.saved(&items, &written);
                                }
                                mismatch = None;
                            }
                            items = written;
                        }
                    }
                }
                SessionEntry::AssistantMessage { turn, text } => {
                    if let Some(attempt) = &mut continuation
                        && attempt.turn == turn
                    {
                        attempt.answered |= answers_pending_item(&items.todos, &text);
                    }
                    if let Some((id, _, acknowledged)) = &mut correction
                        && *id == turn
                        && !text.trim().is_empty()
                    {
                        *acknowledged = correction::acknowledges(&text);
                    }
                    if let Some((id, _, answer)) = &mut pending
                        && *id == turn
                        && !text.trim().is_empty()
                    {
                        *answer = Some(text);
                    }
                }
                SessionEntry::TurnCompleted { turn } => {
                    if let Some(attempt) = continuation.take()
                        && attempt.turn == turn
                        && attempt.rejected
                        && attempt.answered
                    {
                        unsaved_answer = first_unfinished(&items.todos)
                            .map(|index| items.todos[index].content.clone());
                    }
                    if confirmation.take().as_ref() == Some(&turn) {
                        outstanding = correction::Edits::default();
                        unsaved_answer = None;
                    }
                    if let Some((id, edits, true)) = correction.take()
                        && id == turn
                    {
                        outstanding.merge(edits);
                    }
                    if let Some((id, written, Some(answer))) = pending.take()
                        && id == turn
                    {
                        if written != items {
                            retain_unfinished(&mut unsaved_answer, &written.todos);
                            mismatch = if detect {
                                answer_mismatch(&items.todos, &written.todos, &answer)
                            } else {
                                None
                            };
                        }
                        items = written;
                    }
                }
                SessionEntry::TurnStarted { turn, input }
                | SessionEntry::UserMessage { turn, input } => {
                    if detect {
                        continuation = is_continuation(&input).then(|| Continuation {
                            turn: turn.clone(),
                            rejected: false,
                            answered: false,
                        });
                        confirmation = correction::confirms(&input).then(|| turn.clone());
                        correction = correction::Edits::for_request(&input, &items)
                            .map(|edits| (turn, edits, false));
                    }
                }
                SessionEntry::TurnFailed { .. } => {
                    pending = None;
                    correction = None;
                    confirmation = None;
                    continuation = None;
                }
            }
        }
        Snapshot {
            state: items,
            unsaved: outstanding.unresolved(),
            unsaved_answer: unsaved_answer.is_some(),
            mismatch,
        }
    }

    async fn check_replacement(
        &self,
        cx: &ToolContext,
        proposed: &[Item],
    ) -> Result<WriteMode, ToolError> {
        if !self.protect_sequence {
            return Ok(WriteMode::Immediate);
        }
        let Some(log) = self.kernel.get(SESSION) else {
            return Ok(WriteMode::Immediate);
        };
        let records = log
            .read(&cx.session)
            .await
            .map_err(|_| ToolError::NotStarted("could not verify the saved task list".into()))?;
        // Bind the request to the harness call ID. Provider IDs can repeat,
        // and a direct tool invocation may have no associated user turn.
        let mut history = records.iter().enumerate().rev();
        let Some(turn) = history.find_map(|(_, record)| match &record.entry {
            SessionEntry::ToolCall {
                tool_call_id, turn, ..
            } if *tool_call_id == cx.call => Some(turn),
            _ => None,
        }) else {
            return Ok(WriteMode::Immediate);
        };
        let mut guidance = None;
        let start = history.find_map(|(index, record)| match &record.entry {
            SessionEntry::UserMessage { turn: id, input } if id == turn => {
                guidance.get_or_insert(input);
                None
            }
            SessionEntry::TurnStarted { turn: id, input } if id == turn => {
                Some((index, guidance.unwrap_or(input)))
            }
            _ => None,
        });
        let turn = turn.clone();
        if start.is_some_and(|(_, input)| correction::confirms(input)) {
            return Err(ToolError::NotStarted(
                "The user confirmed the saved plan. Leave the list unchanged.".into(),
            ));
        }
        if let Some((index, input)) = start
            && is_continuation(input)
        {
            // The turn's first unfinished item stays fixed across tool rounds.
            // Also protect progress already saved in this turn from rollback.
            let mut records = records.into_iter();
            let snapshot = Self::replay(records.by_ref().take(index), false, true);
            if let Some(reason) = snapshot.pause_reason() {
                return Err(ToolError::NotStarted(format!("List unchanged. {reason}")));
            }
            let original = snapshot.state;
            check_sequence_update(&original.todos, proposed)?;
            let current = Self::from_records(records, true);
            check_sequence_update(&current.todos, proposed)?;
            if !original.todos.is_empty() {
                let saved = if current.todos.is_empty() {
                    original
                } else {
                    current
                };
                return Ok(WriteMode::Staged(turn, saved));
            }
        }
        Ok(WriteMode::Logged(turn))
    }
}

// Items have no persistent IDs. A sequence uses the position and cleaned
// content together so identical labels cannot exchange completion status.
fn check_sequence_update(saved: &[Item], proposed: &[Item]) -> Result<(), ToolError> {
    if saved.is_empty() {
        return Ok(());
    }
    if proposed.len() != saved.len() {
        return Err(ToolError::InvalidInput(format!(
            "List unchanged. Use todo.read and include all {} items in order, \
             including completed and cancelled items. Do not add items.",
            saved.len()
        )));
    }
    let active = first_unfinished(saved);
    for (index, (before, after)) in saved.iter().zip(proposed).enumerate() {
        let reason = if before.content != after.content {
            "keep the original text and order"
        } else if before.status == after.status {
            continue;
        } else if Some(index) != active {
            "advance only the first unfinished item per turn"
        } else if matches!(after.status, Status::Pending | Status::Cancelled) {
            "only move the current item forward to in_progress or completed"
        } else {
            continue;
        };
        return Err(ToolError::InvalidInput(format!(
            "List unchanged. Check item {} with todo.read and {reason} when continuing.",
            index + 1
        )));
    }
    Ok(())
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
        let replacement = if self.0.protect_sequence {
            "On a bare continuation, keep all items in order. An omitted goal and missing or \
             empty decisions retain their saved values. Other writes replace the whole list."
        } else {
            "Omitted data is removed."
        };
        ToolDefinition {
            name: ToolName::new(WRITE_TOOL),
            description: format!(
                "Track multi-step work in this session's visible task list. Send the full goal, \
                 current decisions and todos each time. Replace superseded decisions, mark cancelled \
                 steps, and update progress from pending to in_progress to completed. {replacement} \
                 Send only an empty todos array to clear everything."
            ),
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
        let entry = match self.0.check_replacement(&cx, &items.todos).await? {
            WriteMode::Staged(turn, saved) => {
                Lists::keep(&mut self.0.known(), &cx.session, Cached::Awaiting(turn));
                return Ok(staged_reply(&items, &saved));
            }
            WriteMode::Logged(turn) => Cached::Awaiting(turn),
            WriteMode::Immediate => Cached::Saved(Snapshot {
                state: items,
                ..Default::default()
            }),
        };
        Lists::keep(&mut self.0.known(), &cx.session, entry);
        self.0.notify();
        Ok(text(reply))
    }
}

struct ReadTool(Arc<Lists>);

fn text_output_for_list(items: &TaskState) -> ToolOutput {
    text(listing("To-do list", items))
}

// The second content block may carry a warning, separate from the list.
fn shows_list(output: &ToolOutput, items: &TaskState) -> bool {
    !output.is_error && output.content.first() == text_output_for_list(items).content.first()
}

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
        let snapshot = self.0.get(&cx.session).await;
        let mut output = text_output_for_list(&snapshot.state);
        if let Some(warning) = snapshot.warning() {
            output.content.push(ToolContent::Text(warning.into()));
        }
        Ok(output)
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
        let snapshot = self.0.get(session).await;
        let items = &snapshot.state;
        if items.is_empty() {
            return Ok(View {
                nodes: vec![Node::Text {
                    text: format!("No to-do items. The model keeps this list with `{WRITE_TOOL}`."),
                }],
            });
        }
        let mut nodes = Vec::new();
        if let Some(text) = snapshot.warning() {
            nodes.push(Node::Text { text: text.into() });
        }
        nodes.push(Node::Text {
            text: format!("{}.", summary(items)),
        });
        nodes.push(Node::List {
            items: lines(items),
        });
        Ok(View { nodes })
    }
}

#[cfg(test)]
mod tests;
