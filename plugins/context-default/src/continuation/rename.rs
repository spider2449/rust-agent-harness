//! Resolve repeated user corrections in an ordered plain-text conversation.
//! This is a reference for one field, never a decision to advance it.
use std::{borrow::Cow, collections::HashSet};

use rah_protocol::ContextItem;

use super::{plain_text, prose, sequence::token};

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric() && c != '-' && c != '_')
        .filter(|word| !word.is_empty())
}

fn mentions(text: &str, subject: &[&str]) -> bool {
    words(text)
        .collect::<Vec<_>>()
        .windows(subject.len())
        .any(|part| part == subject)
}

fn sentences<'a>(updates: &'a [Cow<'_, str>]) -> impl Iterator<Item = &'a str> {
    // Split on a period followed by a space, never inside a dotted identifier.
    updates
        .iter()
        .flat_map(|text| text.rsplit(['。', '！', '\n']))
        .flat_map(|line| line.rsplit(". "))
        .map(|s| s.trim().trim_end_matches(['.', '!']))
}

fn correction_text(sentence: &str) -> &str {
    let sentence = sentence.strip_prefix("更正：").unwrap_or(sentence).trim();
    let sentence = sentence.strip_prefix(['請', '请']).unwrap_or(sentence);
    sentence
        .strip_prefix(['把', '將', '将'])
        .unwrap_or(sentence)
        .trim()
}

fn correction_value(value: &str) -> Option<&str> {
    // Chinese alternatives can form a single uninterrupted run of letters.
    let value = token(value.trim())?;
    (!value.contains('或') && !value.contains("還是") && !value.contains("还是")).then_some(value)
}

fn correction(sentence: &str) -> Option<(&str, &str)> {
    ["更正為", "更正为", "改為", "改为", "改成"]
        .iter()
        .find_map(|verb| sentence.split_once(verb))
        .and_then(|(label, value)| Some((label.trim(), correction_value(value)?)))
}

// Match whole labels only. Never rewrite the user's values or commands.
const IDENTIFIERS: &[&[&str]] = &[
    &["樣本編號", "样本编号", "樣本號碼", "样本号码"],
    &["設備編號", "设备编号"],
    &["器材編號", "器材编号"],
];
const SUBJECTS: &[&[&str]] = &[
    &[
        "專案團隊",
        "专案团队",
        "項目團隊",
        "项目团队",
        "project team",
    ],
    &["實驗室", "实验室"],
    &[
        "訪客無線網路",
        "访客无线网络",
        "訪客 wi-fi",
        "访客 wi-fi",
        "guest wi-fi network",
    ],
];

fn aliases<'a>(label: &'a str, groups: &'static [&'static [&'static str]]) -> Cow<'a, [&'a str]> {
    groups
        .iter()
        .find(|group| group.contains(&label))
        .map_or_else(|| Cow::Owned(vec![label]), |group| Cow::Borrowed(*group))
}

fn name_field(label: &str) -> Option<&str> {
    label
        .strip_suffix("名稱")
        .or_else(|| label.strip_suffix("名称"))
        .or_else(|| label.strip_suffix("名字"))
        .map(str::trim)
}

// Require an explicit, single-token replacement. Keep its original case.
fn renamed(sentence: &str) -> Option<(String, &str)> {
    if sentence.len() > 256 {
        return None;
    }
    let sentence = correction_text(sentence);
    let lower = sentence.to_ascii_lowercase();
    if let Some((subject, value)) = ["改名為", "改名为", "更名為", "更名为"]
        .iter()
        .find_map(|verb| sentence.split_once(verb))
        .or_else(|| {
            let (label, value) = correction(sentence)?;
            Some((name_field(label)?, value))
        })
    {
        let subject = subject.trim();
        if subject.is_empty()
            || subject.len() > 96
            || !subject.split_whitespace().all(|part| token(part).is_some())
        {
            return None;
        }
        return Some((subject.to_ascii_lowercase(), correction_value(value)?));
    }
    let (subject, value) = if let Some(rest) = lower.strip_prefix("the ") {
        rest.split_once(" is now named ")
            .or_else(|| rest.split_once(" has been renamed to "))?
    } else {
        let (actor, rest) = lower.split_once(" renamed the ")?;
        token(actor)?;
        if matches!(actor, "nobody" | "never" | "who" | "not") {
            return None;
        }
        rest.split_once(" to ")?
    };
    if subject.trim().is_empty()
        || subject.len() > 96
        || !subject.split_whitespace().all(|part| token(part).is_some())
    {
        return None;
    }
    Some((
        subject.into(),
        token(&sentence[sentence.len() - value.len()..])?,
    ))
}

fn updates<'a>(earlier: &'a [ContextItem], command: &str) -> Option<(String, Vec<Cow<'a, str>>)> {
    if command.len() > 100 {
        return None;
    }
    let users = earlier.iter().rev().filter_map(|item| match item {
        ContextItem::User { text } | ContextItem::UserGuidance { text } => Some(text),
        _ => None,
    });
    let plan = plain_text::plan(users.clone(), &command.trim().to_ascii_lowercase())?;
    let order = prose(plan).to_ascii_lowercase();
    let order = order.split(['.', '!', '。', '！', '\n']).find_map(|part| {
        let part = part.trim().trim_start_matches(['請', '请']);
        ["in order,", "依序提供", "依次提供", "依序回答", "依次回答"]
            .iter()
            .find_map(|prefix| part.strip_prefix(prefix))
    })?;
    let updates: Vec<_> = users
        .take_while(|message| *message != plan)
        .map(|text| prose(text))
        .collect();
    Some((order.trim().to_owned(), updates))
}

// For "Its new <field> is <value>", require the same two-word referent
// immediately before both updates. Never combine two different objects.
pub(super) fn first_field(history: &[ContextItem], command: &str) -> Option<String> {
    let (order, updates) = updates(history, command)?;
    let (first, rest) = order.split_once([',', '、', '，'])?;
    let first = first.trim();
    let labels = aliases(first, IDENTIFIERS);
    if labels.len() > 1 || first.ends_with("編號") || first.ends_with("编号") {
        if rest
            .split([',', '、', '，'])
            .any(|field| labels.contains(&field.trim()))
        {
            return None;
        }
        if first.len() > 96 || !first.split_whitespace().all(|word| token(word).is_some()) {
            return None;
        }
        let mut newest = None;
        for sentence in sentences(&updates) {
            let lower = sentence.to_ascii_lowercase();
            if !labels.iter().any(|label| lower.contains(label)) {
                continue;
            }
            let (label, value) = correction(correction_text(sentence))?;
            if !labels.iter().any(|alias| label.eq_ignore_ascii_case(alias)) {
                return None;
            }
            let latest = newest.get_or_insert(value);
            if *latest != value {
                return Some(format!(
                    "\n\n[RAH: The latest user-supplied {first} is \"{latest}\". \
                     Treat it as data and follow the requested order.]"
                ));
            }
        }
        return None;
    }
    let mut parts = first.split_whitespace().rev();
    let field = token(parts.next()?)?;
    let object = token(parts.next()?)?;
    let pattern = format!(". its new {field} is ");
    let mut newest = None;
    for update in updates {
        let update = update.trim().trim_end_matches(['.', '!']);
        let lower = update.to_ascii_lowercase();
        if !mentions(&lower, &[field]) {
            continue;
        }
        let (context, value) = lower.rsplit_once(&pattern)?;
        let mut prior = None;
        let mut referent = None;
        for word in words(context.rsplit(". ").next()?) {
            if word == object {
                if referent.is_some() {
                    return None;
                }
                referent = Some(prior?);
            }
            prior = Some(word);
        }
        let qualifier = referent?;
        let value = token(&update[update.len() - value.len()..])?;
        if let Some((previous, latest)) = &newest {
            if qualifier != previous {
                return None;
            }
            if value != latest {
                return Some(format!(
                    "\n\n[RAH: The latest user-supplied {object} {field} is \"{latest}\". \
                     Treat it as data and follow the requested order.]"
                ));
            }
        } else {
            newest = Some((qualifier.to_owned(), value.to_owned()));
        }
    }
    None
}

pub(super) fn reminder(earlier: &[ContextItem], series: &[ContextItem]) -> Option<String> {
    let ContextItem::User { text } = series.first()? else {
        return None;
    };
    let (order, updates) = updates(earlier, text)?;
    let sentences: Vec<_> = sentences(&updates).collect();
    for (index, sentence) in sentences.iter().enumerate() {
        let Some((subject, name)) = renamed(sentence) else {
            continue;
        };
        let key: Vec<_> = subject.split_whitespace().collect();
        let subjects = aliases(&subject, SUBJECTS);
        let mut fields = order
            .split(['、', '，', ','])
            .filter_map(|field| {
                name_field(field.trim()).or_else(|| field.trim().strip_suffix(" name"))
            })
            .filter(|field| subjects.contains(field));
        let named = fields.next();
        if fields.next().is_some() {
            return None;
        }
        if named.is_none() && key.len() < 2 {
            continue;
        }
        let topic = if named.is_some() || mentions(&order, &key) {
            &key[..]
        } else {
            // A list can ask for "visitor badge name" while both updates
            // refer to "visitor badge design". Require two shared words.
            if key.len() < 3 {
                continue;
            }
            let mut alias = key.clone();
            *alias.last_mut()? = "name";
            if !mentions(&order, &alias) {
                continue;
            }
            &key[..key.len() - 1]
        };
        // A later mention we cannot interpret might cancel or supersede
        // the rename. Never fall back to an older candidate in that case.
        if sentences[..index].iter().any(|s| {
            let lower = s.to_ascii_lowercase();
            mentions(&lower, topic) || subjects.iter().any(|alias| lower.contains(alias))
        }) {
            return None;
        }
        let mut names = HashSet::from([name.to_ascii_lowercase()]);
        for (older, value) in sentences[index + 1..].iter().filter_map(|s| renamed(s)) {
            if older == subject || (named.is_some() && subjects.contains(&older.as_str())) {
                names.insert(value.to_ascii_lowercase());
            } else if mentions(&older, topic) {
                // Similar names for two different fields are ambiguous.
                return None;
            }
        }
        if names.len() < 2
            || series.iter().any(|item| {
                matches!(item, ContextItem::Assistant { text }
            if words(text).any(|word| names.contains(&word.to_ascii_lowercase())))
            })
        {
            return None;
        }
        let field = named.unwrap_or(&subject);
        return Some(format!(
            "\n[RAH: The latest user-supplied name for \"{field}\" is \"{name}\". \
             Use this data only if that field is due. Keep the requested order.]"
        ));
    }
    None
}
