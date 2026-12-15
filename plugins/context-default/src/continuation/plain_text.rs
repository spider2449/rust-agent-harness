//! Reinforce an explicit reply format without rewriting streamed answers.
use rah_protocol::ContextItem;

use super::{is_follow_up, sequence};

const REMINDER: &str = "For the requested plain-text reply, omit Markdown decoration, including \
bold, backticks and code fences. Preserve literal characters in the answer. Follow any newer \
format instructions from the user.";

fn requested(input: &str) -> Option<bool> {
    super::prose(input)
        .split(['.', '!', '。', '！', ';', '；', '\n'])
        .rev()
        .find_map(|part| {
            let part = part.trim_end();
            if part.ends_with(['?', '？']) {
                return None;
            }
            let part = part.rsplit(['?', '？']).next()?;
            let part = part.trim();
            let part = part.strip_prefix("please ").unwrap_or(part);
            if matches!(
                part,
                "use markdown" | "reply in markdown" | "use markdown instead" | "改用 markdown"
            ) {
                return Some(false);
            }
            (matches!(
                part,
                "plain text only" | "純文字回答" | "请用纯文本回答" | "請用純文字回答"
            ) || (["reply ", "answer ", "return ", "print ", "respond "]
                .iter()
                .any(|prefix| part.starts_with(prefix))
                && [
                    " in plain text",
                    " as plain text",
                    " in plain text only",
                    " as plain text only",
                ]
                .iter()
                .any(|suffix| part.ends_with(suffix))))
            .then_some(true)
        })
}

fn active(items: &[ContextItem]) -> bool {
    let paused = sequence::pauses(items);
    let mut users = items.iter().rev().filter_map(|item| match item {
        ContextItem::User { text } | ContextItem::UserGuidance { text } => Some(text),
        _ => None,
    });
    let Some(anchor) = users.find(|text| {
        !is_follow_up(text) && (!paused(text) || requested(&text.to_ascii_lowercase()).is_some())
    }) else {
        return false;
    };
    let anchor = anchor.trim().to_ascii_lowercase();
    if let Some(plain) = requested(&anchor) {
        return plain;
    }
    plan(users, &anchor)
        .and_then(|text| requested(&text.to_ascii_lowercase()))
        .unwrap_or(false)
}

pub(super) fn plan<'a>(
    mut users: impl Iterator<Item = &'a String>,
    anchor: &str,
) -> Option<&'a String> {
    // An earlier plan can name a short trigger in quotes. Match the entire
    // command, and only consult the latest user message that defines it.
    let command = anchor.trim_end_matches(['.', '!', '。', '！']).trim_end();
    if command.is_empty()
        || command.len() > 96
        || !command
            .chars()
            .all(|c| c.is_alphanumeric() || " -_".contains(c))
    {
        return None;
    }
    let triggers = [
        format!("when i say '{command}'"),
        format!("when i say \"{command}\""),
        format!("我說「{command}」"),
        format!("我说「{command}」"),
    ];
    users.find(|text| {
        let lower = super::prose(text).to_ascii_lowercase();
        triggers.iter().any(|trigger| lower.contains(trigger))
    })
}

pub(super) fn has_reminder(items: &[ContextItem]) -> bool {
    items
        .iter()
        .any(|item| matches!(item, ContextItem::System { text } if text == REMINDER))
}

pub(super) fn remind(items: &mut Vec<ContextItem>) {
    if active(items) && !has_reminder(items) {
        items.insert(
            0,
            ContextItem::System {
                text: REMINDER.into(),
            },
        );
    }
}
