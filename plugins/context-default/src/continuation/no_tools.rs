//! Narrow, user-authored tool restrictions for conversational sequences.
use rah_protocol::ContextItem;

use super::{is_follow_up, sequence};

fn directive(sentence: &str) -> Option<bool> {
    let sentence = sentence
        .strip_prefix("please ")
        .or_else(|| sentence.strip_prefix(['請', '请']))
        .unwrap_or(sentence);
    match sentence {
        "do not use tools"
        | "don't use tools"
        | "never use tools"
        | "no tools"
        | "do not use any tools"
        | "don't use any tools"
        | "never use any tools"
        | "answer without tools"
        | "answer without using tools"
        | "reply without tools"
        | "do not call tools"
        | "don't call tools"
        | "do not call any tools"
        | "don't call any tools"
        | "不要使用工具"
        | "不要使用任何工具"
        | "勿使用工具"
        | "禁止使用工具"
        | "不要呼叫工具"
        | "不要调用工具"
        | "不要調用工具"
        | "不要用工具" => Some(true),
        "use tools" | "you may use tools" | "tools are allowed" | "可以使用工具" => {
            Some(false)
        }
        _ => None,
    }
}

fn restriction(input: &str, scope: Option<&str>) -> Option<bool> {
    super::prose(input)
        .split(['.', '!', '。', '！', ';', '；', '\n'])
        .rev()
        .map(str::trim)
        .find_map(|sentence| {
            if let Some(scope) = scope {
                if let Some(rule) = sentence
                    .strip_suffix(scope)
                    .and_then(|s| s.strip_suffix(" for "))
                {
                    return directive(rule);
                }
                let rule = sentence.strip_prefix(scope)?.strip_prefix(['時', '时'])?;
                return directive(rule.trim_start_matches('，'));
            }
            // A trailing clause can restrict tools, but cannot lift a ban.
            directive(sentence).or_else(|| {
                let (prefix, tail) = sentence.rsplit_once([',', '，'])?;
                if !matches!(
                    prefix.trim(),
                    "answer directly" | "reply directly" | "請直接回答" | "请直接回答" | "直接回答"
                ) {
                    return None;
                }
                directive(tail.trim()).filter(|deny| *deny)
            })
        })
}

pub(super) fn requested(items: &[ContextItem]) -> bool {
    let paused = sequence::pauses(items);
    let mut inputs = items.iter().rev();
    // A new substantive request ends the previous series. Do not look
    // through intervening tasks for unscoped bans.
    let anchor = loop {
        match inputs.next() {
            Some(ContextItem::UserGuidance { text }) => {
                if let Some(deny) = restriction(&text.to_ascii_lowercase(), None) {
                    return deny;
                }
            }
            Some(ContextItem::User { text }) if !is_follow_up(text) => {
                if !paused(text) {
                    break text;
                }
                if let Some(deny) = restriction(&text.to_ascii_lowercase(), None) {
                    return deny;
                }
            }
            None => return false,
            _ => {}
        }
    };
    let anchor = anchor.to_ascii_lowercase();
    if let Some(deny) = restriction(&anchor, None) {
        return deny;
    }
    // A plan may precede its explicit start command by many turns.
    // Require the full subject to match, never a substring of another task.
    let command = anchor
        .trim()
        .trim_end_matches(['.', '!', '。', '！'])
        .trim_end();
    let Some(scope) = command
        .strip_prefix("start ")
        .or_else(|| command.strip_prefix("begin "))
        .or_else(|| command.strip_prefix("開始"))
        .or_else(|| command.strip_prefix("开始"))
        .map(str::trim)
    else {
        return false;
    };
    if scope.is_empty()
        || scope.len() > 96
        || !scope
            .chars()
            .all(|c| c.is_alphanumeric() || " -_".contains(c))
    {
        return false;
    }
    inputs
        .find_map(|item| match item {
            ContextItem::User { text } | ContextItem::UserGuidance { text } => {
                restriction(&text.to_ascii_lowercase(), Some(scope))
            }
            _ => None,
        })
        .unwrap_or(false)
}
