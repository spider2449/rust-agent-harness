//! Track acknowledged edits from the log without issuing any tool calls.
use super::{Status, TaskState, labeled_value, plain_value};
use std::collections::HashMap;

pub(super) const WARNING: &str = "Possible unsaved correction. Check the saved list. Restate the missing edits or send 'Keep the saved plan' to accept the current list.";

pub(super) fn confirms(input: &str) -> bool {
    let input = input
        .trim()
        .trim_end_matches(['.', '!', '。', '！'])
        .trim_end();
    input.eq_ignore_ascii_case("keep the saved plan")
        || matches!(input, "保留原計畫" | "保留原计划")
}

fn label(content: &str) -> &str {
    content.split([':', '：']).next().unwrap_or("").trim()
}

// References are drawn only from the existing list. A change to an unrelated
// item, a status advance or a rewritten progress note is not a correction.
#[derive(Default)]
pub(super) struct Edits {
    labels: HashMap<String, Change>,
    general: bool,
}

enum Change {
    Cancel,
    Value(String),
    Other,
}

// Only infer a target from simple, literal requests. Do not copy the
// original message into the model reminder or turn it into a tool call.
fn change(part: &str, name: &str) -> Change {
    let Some((prefix, suffix)) = part.split_once(name) else {
        return Change::Other;
    };
    if prefix.trim_end().ends_with("cancel") || prefix.trim_end().ends_with("取消") {
        return Change::Cancel;
    }
    for cue in ["again to ", "to ", "is now ", "改成", "改為", "改为"] {
        if let Some(value) = suffix.trim_start().strip_prefix(cue) {
            let value = plain_value(value.split(" and ").next().unwrap_or(""));
            if !value.is_empty() && value.len() <= super::MAX_ITEM_CHARS * 4 {
                return Change::Value(value.to_owned());
            }
        }
    }
    Change::Other
}

impl Edits {
    pub(super) fn for_request(input: &str, saved: &TaskState) -> Option<Self> {
        if !requested(input, saved) {
            return None;
        }
        let lower = input.to_ascii_lowercase();
        let mut labels = HashMap::new();
        for part in lower
            .split(['.', '!', '。', '！', '\n', '，', ',', '；', ';'])
            .filter(|s| edit_cue(s))
        {
            for item in &saved.todos {
                let name = label(&item.content).to_ascii_lowercase();
                if name.chars().count() >= 2 && mentions(part, &name) {
                    let target = change(part, &name);
                    labels.insert(name, target);
                }
            }
        }
        Some(Self {
            general: labels.is_empty(),
            labels,
        })
    }

    pub(super) fn merge(&mut self, missed: Self) {
        self.general |= missed.general;
        self.labels.extend(missed.labels);
    }

    pub(super) fn unresolved(&self) -> bool {
        self.general || !self.labels.is_empty()
    }

    pub(super) fn saved(&mut self, before: &TaskState, after: &TaskState) {
        if before == after {
            return;
        }
        if after.is_empty() {
            *self = Self::default();
            return;
        }
        self.general = false;
        self.labels.retain(|name, change| {
            let mut matching = after
                .todos
                .iter()
                .filter(|item| label(&item.content).eq_ignore_ascii_case(name));
            match change {
                Change::Cancel => !matching.any(|item| item.status == Status::Cancelled),
                Change::Value(expected) => !matching.any(|item| {
                    labeled_value(&item.content)
                        .is_some_and(|(_, value)| value.eq_ignore_ascii_case(expected))
                }),
                Change::Other => matching.any(|new| before.todos.iter().any(|old| old == new)),
            }
        });
    }
}

pub(super) fn acknowledges(reply: &str) -> bool {
    let reply = reply.trim_matches(|c: char| c.is_whitespace() || "*!.。！".contains(c));
    let lower = reply.to_ascii_lowercase();
    if lower.contains(['?', '？'])
        || [
            "not ", "couldn't", "didn't", "can't", "failed", "無法", "无法", "未能", "尚未",
        ]
        .iter()
        .any(|s| lower.contains(s))
    {
        return false;
    }
    let first = lower
        .split(['.', '!', ',', '，', '。', '！', '\n'])
        .next()
        .unwrap_or("")
        .trim();
    matches!(
        first,
        "ready"
            | "done"
            | "ok"
            | "okay"
            | "noted"
            | "updated"
            | "saved"
            | "understood"
            | "got it"
            | "好的"
            | "收到"
            | "已完成"
            | "好"
    ) || [
        "i updated ",
        "i've updated ",
        "i changed ",
        "i've changed ",
        "updated ",
        "saved ",
        "已更新",
        "已修改",
        "已取消",
        "已改",
        "已記錄",
        "已记录",
    ]
    .iter()
    .any(|s| lower.starts_with(s))
}

pub(super) fn requested(input: &str, saved: &TaskState) -> bool {
    if saved.is_empty() || input.contains(['?', '？']) {
        return false;
    }
    let lower = input.to_ascii_lowercase();
    if [
        "do not change",
        "don't change",
        "do not update",
        "don't update",
        "don't cancel",
        "do not cancel",
        "don't save",
        "do not save",
        "no changes",
        "without changing",
        "不要儲存",
        "不要保存",
        "不要修改",
        "不要更新",
        "不要取消",
    ]
    .iter()
    .any(|s| lower.contains(s))
    {
        return false;
    }
    if !edit_cue(&lower) {
        return false;
    }
    references_plan(&lower, saved)
}

pub(super) fn edit_cue(lower: &str) -> bool {
    lower.split_whitespace().any(|word| {
        matches!(
            word,
            "change"
                | "cancel"
                | "replace"
                | "rename"
                | "update"
                | "reopen"
                | "remove"
                | "correct"
                | "reschedule"
        )
    }) || [
        " is now ", "改成", "改為", "改为", "修改", "更新", "取消", "更正", "刪除", "删除",
    ]
    .iter()
    .any(|s| lower.contains(s))
}

fn references_plan(lower: &str, saved: &TaskState) -> bool {
    // Require a reference to the plan or one of its actual labels. A request
    // to change unrelated code followed by "Done" should not flag the plan.
    [
        "task list",
        "to-do",
        "todo list",
        "the plan",
        "our plan",
        "change of plan",
        "任務清單",
        "任务清单",
        "待辦",
        "待办",
        "計畫",
        "计划",
    ]
    .iter()
    .any(|s| mentions(lower, s))
        || saved.todos.iter().any(|item| {
            let name = label(&item.content);
            name.chars().count() >= 2 && mentions(lower, &name.to_ascii_lowercase())
        })
}

// Match English labels as words (e.g. "Stage" is not "staged").
// Chinese labels can be adjacent to the verb without spaces.
fn mentions(input: &str, label: &str) -> bool {
    input.match_indices(label).any(|(start, _)| {
        let end = start + label.len();
        let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
        !input[..start].ends_with(word) && !input[end..].starts_with(word)
    })
}
