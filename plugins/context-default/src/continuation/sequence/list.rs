//! Read one complete, ordered block of user-supplied labels and values.
use super::{MAX_ITEMS, correction_value, token};

const MAX_BYTES: usize = 2048;

// Split on a period followed by a space, never inside a dotted identifier.
pub(super) fn sentences(text: &str) -> impl Iterator<Item = &str> {
    text.split(". ")
        .flat_map(|s| s.split(['!', '。', '！', '\n']))
        .map(str::trim)
        .map(|s| s.strip_suffix('.').unwrap_or(s))
}

fn ordered_values(plan: &str) -> bool {
    let lower = plan.to_ascii_lowercase();
    let values = lower
        .split(|c: char| !c.is_alphanumeric())
        .any(|word| matches!(word, "value" | "values"));
    sentences(&lower).any(|sentence| {
        let text = sentence
            .split_once([':', '：'])
            .map_or(sentence, |(head, _)| head)
            .trim();
        let text = text.strip_prefix(['請', '请']).unwrap_or(text);
        if let Some(rest) = text
            .strip_prefix("依序")
            .or_else(|| text.strip_prefix("依次"))
        {
            return ["提供", "回答", "回覆", "回复", "列出"]
                .iter()
                .any(|verb| rest.starts_with(verb))
                && rest.contains('值');
        }
        values
            && !text.contains("not ")
            && !text.contains("n't ")
            && (text.ends_with(" in order")
                || text.contains(" in order,")
                || text.starts_with("in order,")
                || text
                    .rsplit_once(" in the order ")
                    .is_some_and(|(_, order)| {
                        matches!(order, "shown" | "listed" | "given" | "below")
                    }))
    })
}

// Keep the marker separate so gaps, mixed styles and unlabelled items
// invalidate the block instead of silently shifting the answer position.
fn marker(line: &str) -> Option<(&str, &str)> {
    if let Some(tail) = line.strip_prefix(['-', '*', '•'])
        && (tail.is_empty() || tail.starts_with(char::is_whitespace))
    {
        return Some((&line[..line.len() - tail.len()], tail.trim_start()));
    }
    let tail = line.trim_start_matches(|c: char| c.is_ascii_digit());
    if tail.len() == line.len() {
        return None;
    }
    let body = tail.strip_prefix(['.', ')', '、'])?;
    Some((&line[..line.len() - body.len()], body.trim_start()))
}

fn add<'a>(pairs: &mut Vec<(&'a str, &'a str)>, part: &'a str) -> Option<()> {
    let (label, value) = part.split_once([':', '：'])?;
    let label = token(label.trim())?;
    if pairs.len() == MAX_ITEMS
        || pairs
            .iter()
            .any(|(other, _)| other.eq_ignore_ascii_case(label))
    {
        return None;
    }
    pairs.push((label, correction_value(value)?));
    Some(())
}

pub(super) fn ordered_pairs(plan: &str) -> Option<Vec<(&str, &str)>> {
    if !ordered_values(plan) {
        return None;
    }
    let mut rows = Vec::new();
    let mut ended = false;
    for line in plan.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if (line
            .strip_suffix([':', '：'])
            .is_some_and(|head| !head.contains([':', '：']) && ordered_values(head)))
            || (!line.contains([':', '：']) && marker(line).is_none())
        {
            ended |= !rows.is_empty();
            continue;
        }
        if ended || rows.len() == MAX_ITEMS {
            return None;
        }
        rows.push(line);
    }

    let mut pairs = Vec::new();
    if let [line] = rows.as_slice() {
        let mut lists = sentences(line).filter(|s| s.contains([':', '：']));
        let list = lists.next()?;
        if lists.next().is_some() || list.len() > MAX_BYTES || marker(line).is_some() {
            return None;
        }
        let (head, rest) = list.split_once([':', '：'])?;
        let list = if ordered_values(head) { rest } else { list };
        for part in list.split([',', '，', '、', ';', '；']) {
            add(&mut pairs, part)?;
        }
    } else {
        if rows.iter().map(|row| row.len()).sum::<usize>() > MAX_BYTES {
            return None;
        }
        let mut style = None;
        for (index, line) in rows.into_iter().enumerate() {
            let (prefix, body) = marker(line).unwrap_or(("", line));
            let symbol = prefix.trim_start_matches(|c: char| c.is_ascii_digit());
            if *style.get_or_insert(symbol) != symbol {
                return None;
            }
            if prefix != symbol && prefix.strip_suffix(symbol)?.parse::<usize>().ok()? != index + 1
            {
                return None;
            }
            add(&mut pairs, body.strip_suffix(['.', '。']).unwrap_or(body))?;
        }
    }
    (pairs.len() >= 2).then_some(pairs)
}
