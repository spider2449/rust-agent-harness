//! Bounded excerpts shared by read-only text tools.

use std::{borrow::Cow, num::NonZeroUsize, ops::Range};

/// Return up to 300 source characters around a UTF-8 byte match. Borrow the
/// original line when it fits. Mark each clipped edge, including long matches.
pub fn search_excerpt(line: &str, matched: Range<usize>) -> Cow<'_, str> {
    const LIMIT: usize = 300;
    let len = line.chars().count();
    if len <= LIMIT {
        return Cow::Borrowed(line);
    }
    let left = line.floor_char_boundary(matched.start);
    let right = line.ceil_char_boundary(matched.end).max(left);
    let room = LIMIT.saturating_sub(line[left..right].chars().count());
    let start = line[..left]
        .chars()
        .count()
        .saturating_sub(room / 2)
        .min(len - LIMIT);
    let mut excerpt = String::new();
    if start > 0 {
        excerpt.push('…');
    }
    excerpt.extend(line.chars().skip(start).take(LIMIT));
    if start + LIMIT < len {
        excerpt.push('…');
    }
    Cow::Owned(excerpt)
}

/// Select one-based lines without normalizing CRLF or a missing final newline.
/// Requests beyond EOF yield empty text. Bounds are applied to existing data
/// and never used as allocation sizes.
pub fn select_lines(
    mut text: String,
    start_line: Option<NonZeroUsize>,
    line_count: Option<NonZeroUsize>,
) -> String {
    let skip = start_line.map_or(0, |n| n.get() - 1);
    if skip == 0 && line_count.is_none() {
        return text;
    }
    let mut lines = text.split_inclusive('\n');
    let start: usize = lines.by_ref().take(skip).map(str::len).sum();
    if let Some(count) = line_count {
        let len: usize = lines.take(count.get()).map(str::len).sum();
        text.truncate(start + len);
    }
    text.drain(..start);
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excerpts_preserve_matches_at_both_edges_and_in_the_middle() {
        for (left, right) in [(0, 500), (295, 500), (500, 500), (500, 0)] {
            let line = format!("{}MARK=中文{}", "林".repeat(left), "🌲".repeat(right));
            let start = line.find("MARK").unwrap();
            let excerpt = search_excerpt(&line, start..start + 4);
            assert!(excerpt.contains("MARK=中文"));
            assert_eq!(excerpt.starts_with('…'), left > 0);
            assert_eq!(excerpt.ends_with('…'), right > 0);
            assert!(excerpt.chars().count() <= 302);
        }
        let line = "字".repeat(600);
        assert_eq!(
            search_excerpt(&line, 0..line.len()),
            format!("{}…", "字".repeat(300))
        );
        assert_eq!(
            search_excerpt(&line, line.len()..line.len()),
            format!("…{}", "字".repeat(300))
        );
    }
}
