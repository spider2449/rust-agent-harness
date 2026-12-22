//! Opt-in, request-local continuation hints before and after history trimming.
use rah_api::{Scope, hooks::ModelBeforeRequest};
use rah_protocol::ContextItem;

mod aliases;
mod no_tools;
mod plain_text;
mod rename;
mod sequence;

pub use aliases::ContinuationAliases;

// A later mention can invalidate a correction. Allow adjacent Chinese
// verbs ("取消ID") without treating "ID" inside "Riverside" as a mention.
fn mentions_label(text: &str, label: &str) -> bool {
    let ascii_word = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_');
    text.match_indices(label).any(|(start, _)| {
        let end = start + label.len();
        !(label.starts_with(ascii_word) && text[..start].ends_with(ascii_word)
            || label.ends_with(ascii_word) && text[end..].starts_with(ascii_word))
    })
}

// Match directives in user prose, leaving fenced examples in the original
// model input. A longer opening fence can contain shorter example fences.
fn prose(input: &str) -> std::borrow::Cow<'_, str> {
    if !input.contains("```") && !input.contains("~~~") {
        return input.into();
    }
    let mut output = String::new();
    let mut fence: Option<(char, usize)> = None;
    for line in input.lines() {
        let trimmed = line.trim();
        if let Some((marker, width)) = fence {
            if trimmed.len() >= width && trimmed.trim_matches(marker).is_empty() {
                fence = None;
            }
        } else if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            let marker = if trimmed.starts_with('`') { '`' } else { '~' };
            fence = Some((
                marker,
                trimmed.len() - trimmed.trim_start_matches(marker).len(),
            ));
        } else {
            output.push_str(line);
            output.push('\n');
        }
    }
    output.into()
}

pub(super) fn register(scope: &mut Scope) {
    // Read original user input before task reminders (25), tool
    // selection and window trimming. Never grant tool permissions.
    scope.hook_waterfall::<ModelBeforeRequest, _, _>(30, |mut request| {
        if !request.tools.is_empty() && no_tools::requested(&request.items) {
            request.tools.clear();
        }
        plain_text::remind(&mut request.items);
        std::future::ready(request)
    });
    // After saved-task hints (25), before automatic compaction (10).
    // A decorated command is no longer a bare follow-up at priority 0.
    scope.hook_waterfall::<ModelBeforeRequest, _, _>(24, |mut request| {
        hint_continuation(&mut request.items, Stage::BeforeTrim);
        std::future::ready(request)
    });
}

pub(super) fn after_trim(items: &mut [ContextItem], aliases: &ContinuationAliases) {
    hint_continuation(items, Stage::AfterTrim(aliases));
}

enum Stage<'a> {
    BeforeTrim,
    AfterTrim(&'a ContinuationAliases),
}

const CONTINUATION_HINT: &str = "\n\n[RAH continuation reminder: Continue with the next pending item only. \
Skip completed or cancelled work. Read the most recent user messages again, especially the final changes. \
If something changed multiple times, use ONLY the very last update, even if an earlier update sounds final. \
For a sequence of values, answer the direct question 'What is the latest value of this item?' \
Use a corrected value in place of the old one. Check for remaining items before ending. \
If the user ruled out tools for this task, answer directly without calling any tool. \
Return only the requested output in the exact format specified. Respect the stopping condition. \
If the task or progress is unclear, ask for clarification before acting.]";

fn is_follow_up(input: &str) -> bool {
    let text = input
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
    .any(|word| text.eq_ignore_ascii_case(word))
        || matches!(text, "繼續" | "继续" | "下一步" | "請繼續" | "请继续")
}

// Explicit pauses work even if the list cannot be parsed.
fn keeps_place(input: &str) -> bool {
    prose(input)
        .split(['.', '!', '。', '！', ';', '；', '\n'])
        .any(|part| {
            let part = part
                .rsplit(['?', '？'])
                .next()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            matches!(
                part.strip_prefix("please ").unwrap_or(&part),
                "do not advance"
                    | "don't advance"
                    | "keep my place"
                    | "do not advance the sequence"
                    | "不要往下"
                    | "請不要往下"
                    | "请不要往下"
                    | "保持目前進度"
                    | "保持当前进度"
            )
        })
}

// Count visible replies, never infer completed work or copy model text into
// a user message. Require the starting exchange to survive window trimming.
fn visible_replies(mut history: &[ContextItem]) -> Option<(usize, usize)> {
    let paused = sequence::pauses(history);
    let mut count = 0;
    let mut skipped = 0;
    while let [
        rest @ ..,
        ContextItem::User { text },
        ContextItem::Assistant { text: answer },
    ] = history
    {
        if text.trim().is_empty() || answer.trim().is_empty() {
            return None;
        }
        history = rest;
        if paused(text) {
            skipped += 1;
            continue;
        }
        if answer.trim_end().ends_with(['?', '？']) {
            return None;
        }
        count += 1;
        if !is_follow_up(text) {
            return Some((count, skipped));
        }
    }
    None
}

fn hint_continuation(items: &mut [ContextItem], stage: Stage<'_>) {
    let user = |item: &ContextItem| {
        matches!(
            item,
            ContextItem::User { .. } | ContextItem::UserGuidance { .. }
        )
    };
    let Some(index) = items.iter().rposition(user) else {
        return;
    };
    let (history, turn) = items.split_at_mut(index);
    let input = match &mut turn[0] {
        ContextItem::User { text } | ContextItem::UserGuidance { text } => text,
        _ => return,
    };
    if !history.iter().any(user) {
        return;
    }
    let plain = plain_text::has_reminder(history);
    if !is_follow_up(input) {
        if let Stage::AfterTrim(aliases) = stage
            && plain
            && let Some(note) = rename::first_field(history, input, &aliases.identifiers)
        {
            input.push_str(&note);
        }
        return;
    }
    if matches!(stage, Stage::BeforeTrim) && !plain {
        return;
    }
    let replies = visible_replies(history);
    // Only a verified value or end condition can be carried through a cut.
    // A generic reply count must describe the history the model can see.
    let verified = if matches!(stage, Stage::BeforeTrim) {
        let Some((count, skipped)) = replies else {
            return;
        };
        let (earlier, series) = history.split_at(history.len() - 2 * (count + skipped));
        let Some(note) = sequence::reminder(earlier, series) else {
            return;
        };
        Some(note)
    } else {
        None
    };
    input.push_str(CONTINUATION_HINT);
    if let Some((count, skipped)) = replies {
        if skipped > 0 {
            input.push_str(
                "\n[RAH: Keep all corrections and cancellations. Exclude exchanges marked as pauses \
                 and questions about individual values from the answer count, even if the value was given.]",
            );
        }
        input.push_str(&format!(
            "\n[RAH visible replies since the start of this sequence, including its reply: {count}. \
             Check those replies against the requested order. A reply alone does not prove completion.]"
        ));
        if count > 1 {
            // The reply count gives a candidate position, never a completion
            // decision. A clarification or correction can also take a turn.
            if plain {
                input.push_str(&format!(
                    "\n[RAH sequence check: For one value per turn, remove cancelled items first. \
                     Match each earlier answer to one item in order. If each reply supplied one \
                     value, check position {} in that filtered list (first position is 1). \
                     Return the first unanswered value. End only if every active item has a \
                     matching earlier answer.]",
                    count + 1
                ));
            }
            input.push_str(
                "\n[RAH: If the user requested one plain value per reply, give only that value, \
                 including on the last item. Omit recaps and formatting. Give a requested end \
                 message by itself once all values have already been returned.]",
            );
        }
        if let Some(note) = verified {
            input.push_str(&note);
        } else if let Stage::AfterTrim(aliases) = stage
            && plain
            && skipped == 0
        {
            let (earlier, series) = history.split_at(history.len() - 2 * count);
            if let Some(note) = rename::reminder(earlier, series, &aliases.subjects) {
                input.push_str(&note);
            }
        }
    }
}

#[cfg(test)]
mod tests;
