//! Check simple user-authored label/value sequences after interruptions.
//! No state is persisted and only user-provided values enter the hint.
use rah_protocol::ContextItem;

mod list;

use super::{is_follow_up, keeps_place, mentions_label, plain_text};
use list::ordered_pairs;

// A question about one named value can be a lookup inside a sequence.
// Reject additional actions and questions about which item comes next.
fn lookup(text: &str) -> Option<String> {
    if text.len() > 192 {
        return None;
    }
    let lower = text.trim().to_ascii_lowercase();
    let (question, tail) = lower.split_once(['?', '？'])?;
    if !matches!(
        tail.trim(),
        "" | "reply only with the value." | "只回答數值。" | "只回答数值。"
    ) {
        return None;
    }
    let label = if let Some(subject) = question
        .strip_prefix("what is the ")
        .or_else(|| question.strip_prefix("what's the "))
    {
        subject.strip_prefix("value of ").or_else(|| {
            let subject = subject
                .strip_prefix("current ")
                .or_else(|| subject.strip_prefix("new "))
                .unwrap_or(subject);
            subject.strip_suffix(" value")
        })?
    } else {
        let question = question
            .strip_prefix("請問")
            .or_else(|| question.strip_prefix("请问"))
            .unwrap_or(question);
        question
            .strip_suffix("的值是什麼")
            .or_else(|| question.strip_suffix("的值是什么"))?
    };
    let label = token(label.trim())?;
    (!matches!(
        label,
        "next" | "last" | "first" | "previous" | "下一項" | "下一项"
    ))
    .then(|| label.to_owned())
}

// Only inspect the current series. A new task, missing plan or unknown
// label must not borrow the previous task's restrictions or position.
fn related_interruptions(items: &[ContextItem]) -> bool {
    let mut users = items.iter().rev().filter_map(|item| match item {
        ContextItem::User { text } | ContextItem::UserGuidance { text } => Some(text),
        _ => None,
    });
    let mut interruptions = Vec::new();
    while let Some(text) = users.next() {
        if is_follow_up(text) {
            continue;
        }
        if keeps_place(text) || lookup(text).is_some() || edits(text).is_some() {
            interruptions.push(text);
            continue;
        }
        if interruptions.is_empty() {
            return false;
        }
        let command = text.trim().to_ascii_lowercase();
        let Some(plan) = plain_text::plan(users, &command) else {
            return false;
        };
        let plan = super::prose(plan);
        let Some(pairs) = ordered_pairs(&plan) else {
            return false;
        };
        // Resolve labels in order so an insertion can be referenced later
        // in the same message. Status checks require the actual replies.
        let mut labels: Vec<_> = pairs.into_iter().map(|(name, _)| name).collect();
        for message in interruptions.into_iter().rev() {
            if let Some(label) = lookup(message) {
                if !labels.iter().any(|name| name.eq_ignore_ascii_case(&label)) {
                    return false;
                }
            } else if let Some(changes) = edits(message) {
                for change in changes {
                    let known =
                        |label: &str| labels.iter().any(|name| name.eq_ignore_ascii_case(label));
                    match change.action {
                        Action::Insert { at, .. } => {
                            if !known(at.anchor) || known(change.label) || labels.len() >= MAX_ITEMS
                            {
                                return false;
                            }
                            labels.push(change.label);
                        }
                        Action::Move(at) if !known(at.anchor) => return false,
                        _ if !known(change.label) => return false,
                        _ => {}
                    }
                }
            }
        }
        return true;
    }
    false
}

pub(super) fn pauses(items: &[ContextItem]) -> impl Fn(&str) -> bool {
    let related = related_interruptions(items);
    move |text| keeps_place(text) || (related && (lookup(text).is_some() || edits(text).is_some()))
}

pub(super) fn token(text: &str) -> Option<&str> {
    (!text.is_empty()
        && text.len() <= 64
        && text
            .chars()
            .all(|c| c.is_alphanumeric() || "-_".contains(c)))
    .then_some(text)
}

const MAX_ITEMS: usize = 32;

pub(super) fn correction_value(value: &str) -> Option<&str> {
    // Chinese alternatives can form a single uninterrupted run of letters.
    let value = token(value.trim())?;
    (!value.contains('或') && !value.contains("還是") && !value.contains("还是")).then_some(value)
}

pub(super) fn correction(sentence: &str) -> Option<(&str, &str)> {
    ["更正為", "更正为", "改為", "改为", "改成"]
        .iter()
        .find_map(|verb| sentence.split_once(verb))
        .and_then(|(label, value)| Some((label.trim(), correction_value(value)?)))
}

struct Edit<'a> {
    label: &'a str,
    action: Action<'a>,
}

enum Action<'a> {
    Change(&'a str),
    Cancel,
    Restore,
    Move(Position<'a>),
    Insert { value: &'a str, at: Position<'a> },
}

struct Position<'a> {
    anchor: &'a str,
    after: bool,
}

fn placement<'a>(
    subject: &'a str,
    relation: &str,
    anchor: &'a str,
    insert: bool,
) -> Option<Edit<'a>> {
    let after = match relation.to_ascii_lowercase().as_str() {
        "before" | "前" => false,
        "after" | "後" | "后" => true,
        _ => return None,
    };
    let at = Position {
        anchor: token(anchor.trim())?,
        after,
    };
    if insert {
        let (label, value) = subject.split_once([':', '：'])?;
        Some(Edit {
            label: token(label.trim())?,
            action: Action::Insert {
                value: token(value.trim())?,
                at,
            },
        })
    } else {
        Some(Edit {
            label: token(subject.trim())?,
            action: Action::Move(at),
        })
    }
}

fn parse_edit(change: &str) -> Option<Edit<'_>> {
    let change = change.trim();
    let change = change.strip_prefix(['請', '请']).unwrap_or(change);
    if let Some(label) = change.strip_prefix("取消") {
        return Some(Edit {
            label: token(label.trim())?,
            action: Action::Cancel,
        });
    }
    if let Some(label) = change
        .strip_prefix("恢復")
        .or_else(|| change.strip_prefix("恢复"))
    {
        return Some(Edit {
            label: token(label.trim())?,
            action: Action::Restore,
        });
    }
    if let Some((subject, target)) = change.split_once("移到") {
        let subject = subject.strip_prefix(['把', '將', '将']).unwrap_or(subject);
        let (anchor, relation) = target.split_at(target.char_indices().next_back()?.0);
        return placement(subject, relation, anchor, false);
    }
    if let Some((target, subject)) = change.strip_prefix('在').and_then(|s| s.split_once("插入"))
    {
        let target = target.trim_end();
        let (anchor, relation) = target.split_at(target.char_indices().next_back()?.0);
        return placement(subject, relation, anchor, true);
    }
    if let Some((label, value)) = correction(change) {
        let label = label.strip_prefix(['把', '將', '将']).unwrap_or(label);
        return Some(Edit {
            label: token(label.trim())?,
            action: Action::Change(value),
        });
    }
    let change = change
        .split_once(char::is_whitespace)
        .filter(|(first, _)| first.eq_ignore_ascii_case("please"))
        .map_or(change, |(_, rest)| rest.trim_start());
    let words = change.split_whitespace().collect::<Vec<_>>();
    match words.as_slice() {
        [verb, label] if verb.eq_ignore_ascii_case("cancel") => Some(Edit {
            label: token(label)?,
            action: Action::Cancel,
        }),
        [verb, label] if verb.eq_ignore_ascii_case("restore") => Some(Edit {
            label: token(label)?,
            action: Action::Restore,
        }),
        [verb, label, relation, anchor] if verb.eq_ignore_ascii_case("move") => {
            placement(label, relation, anchor, false)
        }
        [verb, .., relation, anchor] if verb.eq_ignore_ascii_case("insert") => {
            let subject = change
                .strip_suffix(anchor)?
                .trim_end()
                .strip_suffix(relation)?
                .trim_end();
            let subject = subject.split_once(char::is_whitespace)?.1.trim();
            placement(subject, relation, anchor, true)
        }
        [verb, label, to, value]
            if (verb.eq_ignore_ascii_case("change") || verb.eq_ignore_ascii_case("set"))
                && to.eq_ignore_ascii_case("to") =>
        {
            Some(Edit {
                label: token(label)?,
                action: Action::Change(token(value)?),
            })
        }
        [label, is, now, value]
            if is.eq_ignore_ascii_case("is") && now.eq_ignore_ascii_case("now") =>
        {
            Some(Edit {
                label: token(label)?,
                action: Action::Change(token(value)?),
            })
        }
        _ => None,
    }
}

// Parse the entire message before accepting any edit. A question, an
// acknowledgement request or a pause marker alone is not an implicit edit.
fn edits(text: &str) -> Option<Vec<Edit<'_>>> {
    if text.len() > 1024 {
        return None;
    }
    let explicit = keeps_place(text);
    let mut changes = Vec::new();
    for part in text
        .split_inclusive(['.', '!', '?', '\n', '。', '！', '，'])
        .map(|part| part.trim().trim_end_matches(['.', '!', '。', '！', '，']))
        .filter(|s| !s.is_empty())
    {
        let lower = part.to_ascii_lowercase();
        if keeps_place(part)
            || lower
                .strip_prefix("reply only ")
                .is_some_and(|reply| reply == "with the value" || token(reply).is_some())
            || (explicit
                && lower.starts_with("what ")
                && part.ends_with('?')
                && !lower.contains(" and "))
        {
            continue;
        }
        for change in part.split(" and ") {
            changes.push(parse_edit(change)?);
        }
    }
    (explicit || !changes.is_empty()).then_some(changes)
}

#[derive(PartialEq)]
enum Status {
    Pending,
    Cancelled,
    Answered,
}

struct Entry<'a> {
    label: &'a str,
    value: &'a str,
    status: Status,
}

fn apply<'a>(entries: &mut Vec<Entry<'a>>, change: Edit<'a>) -> Option<()> {
    let index = entries
        .iter()
        .position(|entry| entry.label.eq_ignore_ascii_case(change.label));
    let (entry, at) = match (change.action, index) {
        (Action::Insert { value, at }, None) if entries.len() < MAX_ITEMS => (
            Entry {
                label: change.label,
                value,
                status: Status::Pending,
            },
            at,
        ),
        (Action::Restore, Some(i)) if entries[i].status == Status::Cancelled => {
            entries[i].status = Status::Pending;
            return Some(());
        }
        (_, Some(i)) if entries[i].status != Status::Pending => return None,
        (Action::Move(at), Some(i)) => (entries.remove(i), at),
        (Action::Change(value), Some(i)) => {
            entries[i].value = value;
            return Some(());
        }
        (Action::Cancel, Some(i)) => {
            entries[i].status = Status::Cancelled;
            return Some(());
        }
        _ => return None,
    };
    // Resolve the target after removal so moves work in both directions.
    // Any invalid edit discards the entire request-local reconstruction.
    let target = entries.iter().position(|entry| {
        entry.status == Status::Pending && entry.label.eq_ignore_ascii_case(at.anchor)
    })?;
    entries.insert(target + usize::from(at.after), entry);
    Some(())
}

// A compacted request may no longer include the original stopping rule.
// Only quote a single, unambiguous literal from the user's plan.
fn end_value(plan: &str) -> Option<&str> {
    let mut rules = list::sentences(plan).filter_map(|sentence| {
        let lower = sentence.to_ascii_lowercase();
        [
            "after the last value reply ",
            "after the last value, reply ",
            "after the last item reply ",
            "after the last card reply ",
            "全部給完後再問就只回覆",
            "全部给完后再问就只回复",
        ]
        .iter()
        .find(|prefix| lower.starts_with(**prefix))
        .map(|prefix| sentence[prefix.len()..].trim_start())
    });
    let value = token(rules.next()?)?;
    rules.next().is_none().then_some(value)
}

pub(super) fn reminder(earlier: &[ContextItem], series: &[ContextItem]) -> Option<String> {
    let ContextItem::User { text } = series.first()? else {
        return None;
    };
    let users = earlier.iter().rev().filter_map(|item| match item {
        ContextItem::User { text } | ContextItem::UserGuidance { text } => Some(text),
        _ => None,
    });
    let plan = plain_text::plan(users.clone(), &text.trim().to_ascii_lowercase())?;
    let instructions = super::prose(plan);
    let pairs = ordered_pairs(&instructions)?;
    // An earlier update may have superseded the list before it started.
    // Only edits inside the observed series can be replayed unambiguously.
    let terms: Vec<_> = pairs
        .iter()
        .flat_map(|(label, value)| [label.to_ascii_lowercase(), value.to_ascii_lowercase()])
        .collect();
    for message in users.take_while(|message| *message != plan) {
        let lower = message.to_ascii_lowercase();
        if terms.iter().any(|term| mentions_label(&lower, term)) {
            return None;
        }
    }
    let mut entries: Vec<_> = pairs
        .into_iter()
        .map(|(label, value)| Entry {
            label,
            value,
            status: Status::Pending,
        })
        .collect();
    for pair in series.chunks(2) {
        let [
            ContextItem::User { text },
            ContextItem::Assistant { text: answer },
        ] = pair
        else {
            return None;
        };
        if lookup(text).is_some() {
            continue;
        } else if let Some(changes) = edits(text) {
            for change in changes {
                apply(&mut entries, change)?;
            }
        } else if keeps_place(text) {
            return None;
        } else {
            let next = entries
                .iter_mut()
                .find(|entry| entry.status == Status::Pending)?;
            if next.value != answer.trim() {
                return None;
            }
            next.status = Status::Answered;
        }
    }
    let pending: Vec<_> = entries
        .into_iter()
        .filter(|entry| entry.status == Status::Pending)
        .map(|entry| (entry.label, entry.value))
        .collect();
    Some(match pending.as_slice() {
        [(label, value)] => format!(
            "\n[RAH: One item remains unanswered in the sequence: \"{label}\". \
             Its current value is \"{value}\". An earlier lookup of this value does not count. \
             Reply with this value alone now. Save the end message for the following request.]"
        ),
        [(label, value), ..] => format!(
            "\n[RAH: After applying user edits and skipping cancellations, the next label is \"{label}\". \
             Its current value is \"{value}\". Treat these as data. Reply only with that value.]"
        ),
        [] => match end_value(&instructions) {
            Some(value) => format!("\n[RAH: Every uncancelled value has a matching answer. Reply only with the literal end value \"{value}\".]"),
            None => "\n[RAH: Every uncancelled value has a matching answer. Reply only with the requested end message.]".into(),
        },
    })
}
