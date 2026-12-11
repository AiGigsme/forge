//! In-file find/replace and go-to-line core logic (Forge 0.18, P0 #4).
//!
//! GUI-free and char-index based, matching the editor rope's char
//! addressing. Case-insensitive matching expands each character through
//! `to_lowercase` with an owner map back to original char indices, so
//! expansions like `İ` → `i̇` still report correct ranges instead of
//! silently misaligning. Overlapping matches are reported (advance by one
//! normalized char), as in most editors' match counts.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FindMatch {
    /// Char index of the first matched char.
    pub start: usize,
    /// Char index one past the last matched char.
    pub end: usize,
}

/// All non-overlapping-filtered occurrences of `query` in `text`, in order.
/// Overlapping occurrences are included. Empty query yields no matches.
pub fn find_matches(text: &str, query: &str, case_sensitive: bool) -> Vec<FindMatch> {
    if query.is_empty() || text.is_empty() {
        return Vec::new();
    }
    let (haystack, owner) = normalize(text, case_sensitive);
    let needle: Vec<char> = if case_sensitive {
        query.chars().collect()
    } else {
        query.chars().flat_map(char::to_lowercase).collect()
    };
    if needle.is_empty() || needle.len() > haystack.len() {
        return Vec::new();
    }
    let mut matches = Vec::new();
    let mut last_start: Option<usize> = None;
    for start in 0..=(haystack.len() - needle.len()) {
        if haystack[start..start + needle.len()] == needle[..] {
            let char_start = owner[start];
            if last_start == Some(char_start) {
                continue;
            }
            let char_end = owner[start + needle.len() - 1] + 1;
            matches.push(FindMatch {
                start: char_start,
                end: char_end,
            });
            last_start = Some(char_start);
        }
    }
    matches
}

fn normalize(text: &str, case_sensitive: bool) -> (Vec<char>, Vec<usize>) {
    let mut chars = Vec::with_capacity(text.chars().count());
    let mut owner = Vec::with_capacity(text.chars().count());
    for (index, character) in text.chars().enumerate() {
        if case_sensitive {
            chars.push(character);
            owner.push(index);
        } else {
            for lowered in character.to_lowercase() {
                chars.push(lowered);
                owner.push(index);
            }
        }
    }
    (chars, owner)
}

/// Pick the match index to jump to when moving forward/backward from
/// `current` (the previously selected match, if any) relative to the
/// cursor char position. Returns `None` when there are no matches, or when
/// movement would leave the document without wrapping.
pub fn step_match(
    matches: &[FindMatch],
    current: Option<usize>,
    cursor_char: usize,
    forward: bool,
    wrap: bool,
) -> Option<usize> {
    if matches.is_empty() {
        return None;
    }
    if forward {
        let next = match current {
            Some(index) => Some(index + 1),
            None => matches.iter().position(|m| m.start >= cursor_char),
        };
        match next {
            Some(index) if index < matches.len() => Some(index),
            _ if wrap => Some(0),
            _ => None,
        }
    } else {
        let previous = match current {
            Some(index) if index > 0 => Some(index - 1),
            Some(_) => None,
            None => matches
                .iter()
                .rposition(|m| m.end <= cursor_char)
                .or_else(|| matches.iter().rposition(|m| m.start < cursor_char)),
        };
        match previous {
            Some(index) => Some(index),
            None if wrap => Some(matches.len() - 1),
            _ => None,
        }
    }
}

/// Replace every match of `query` in `text` in a single pass over the
/// original matches (replacement text is never rescanned). Returns the new
/// text and the number of replacements.
pub fn replace_all_text(
    text: &str,
    query: &str,
    replacement: &str,
    case_sensitive: bool,
) -> (String, usize) {
    let matches = find_matches(text, query, case_sensitive);
    if matches.is_empty() {
        return (text.to_owned(), 0);
    }
    let chars: Vec<char> = text.chars().collect();
    let mut output = String::with_capacity(text.len());
    let mut cursor = 0usize;
    for matched in &matches {
        output.extend(&chars[cursor..matched.start]);
        output.push_str(replacement);
        cursor = matched.end;
    }
    output.extend(&chars[cursor..]);
    (output, matches.len())
}

/// Parse a go-to-line spec: `"12"` or `"12:5"` (1-based line, 1-based
/// column in chars). Line must be ≥ 1; column defaults to 1.
pub fn parse_goto(input: &str) -> Option<(usize, usize)> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (line_part, col_part) = match trimmed.split_once(':') {
        Some((line, col)) => (line, Some(col)),
        None => (trimmed, None),
    };
    let line: usize = line_part.trim().parse().ok()?;
    if line == 0 {
        return None;
    }
    let col = match col_part {
        Some(col) => {
            let col: usize = col.trim().parse().ok()?;
            if col == 0 {
                return None;
            }
            col
        }
        None => 1,
    };
    Some((line, col))
}

/// Char index for a 1-based (line, column) position in `text`, clamped to
/// the document end and to the target line's length (excluding its
/// newline). Line 1 is the first line; an empty text yields 0.
pub fn goto_char_index(text: &str, line: usize, column: usize) -> usize {
    if text.is_empty() || line == 0 {
        return 0;
    }
    let mut char_index = 0usize;
    for (current_line, segment) in text.split_inclusive('\n').enumerate() {
        let segment_chars = segment.chars().count();
        let body_chars = if segment.ends_with('\n') {
            segment_chars - 1
        } else {
            segment_chars
        };
        if current_line + 1 == line {
            let offset = column.saturating_sub(1).min(body_chars);
            return char_index + offset;
        }
        char_index += segment_chars;
    }
    // Past the last line: clamp to the end (after any trailing newline the
    // split produced no final segment, so this is the doc end).
    text.chars().count()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn starts(matches: &[FindMatch]) -> Vec<usize> {
        matches.iter().map(|m| m.start).collect()
    }

    #[test]
    fn finds_multiple_matches_with_char_ranges() {
        let matches = find_matches("foo bar foo\nfoo", "foo", true);
        assert_eq!(starts(&matches), vec![0, 8, 12]);
        assert!(matches.iter().all(|m| m.end - m.start == 3));
        assert!(find_matches("abc", "", true).is_empty());
        assert!(find_matches("", "x", true).is_empty());
        assert!(find_matches("ab", "abc", true).is_empty());
    }

    #[test]
    fn case_insensitive_matching_and_sensitive_filtering() {
        let text = "Foo fOO foo";
        let insensitive = find_matches(text, "foo", false);
        assert_eq!(insensitive.len(), 3);
        let sensitive = find_matches(text, "foo", true);
        assert_eq!(sensitive.len(), 1);
        assert_eq!(sensitive[0].start, 8);
        // Query casing does not matter when insensitive.
        assert_eq!(find_matches(text, "FOO", false).len(), 3);
    }

    #[test]
    fn overlapping_matches_are_reported() {
        let matches = find_matches("aaaa", "aa", true);
        assert_eq!(starts(&matches), vec![0, 1, 2]);
    }

    #[test]
    fn unicode_positions_are_char_indices() {
        // 🦀 is one char; "x" after it is char index 1.
        let matches = find_matches("🦀x🦀x", "x", true);
        assert_eq!(starts(&matches), vec![1, 3]);
        assert!(matches.iter().all(|m| m.end == m.start + 1));
        // Emoji query matches by char, not byte.
        let crab = find_matches("a🦀b🦀", "🦀", true);
        assert_eq!(starts(&crab), vec![1, 3]);
    }

    #[test]
    fn case_insensitive_expansion_keeps_original_indices() {
        // 'İ' (U+0130) lowercases to 'i' + combining dot above (2 chars).
        let matches = find_matches("aİb", "i\u{307}", false);
        assert_eq!(matches.len(), 1);
        assert_eq!((matches[0].start, matches[0].end), (1, 2));
        // And the reverse: query 'İ' finds a literal i+dot sequence.
        let matches = find_matches("xi\u{307}y", "İ", false);
        assert_eq!(matches.len(), 1);
        assert_eq!((matches[0].start, matches[0].end), (1, 3));
    }

    #[test]
    fn step_match_wraps_and_stops_at_ends() {
        let matches = find_matches("a a a", "a", true);
        // From no current match, forward lands on first at/after cursor.
        assert_eq!(step_match(&matches, None, 0, true, false), Some(0));
        assert_eq!(step_match(&matches, None, 1, true, false), Some(1));
        assert_eq!(step_match(&matches, Some(0), 0, true, false), Some(1));
        assert_eq!(step_match(&matches, Some(2), 4, true, false), None);
        assert_eq!(step_match(&matches, Some(2), 4, true, true), Some(0));
        // Backward.
        assert_eq!(step_match(&matches, Some(2), 4, false, false), Some(1));
        assert_eq!(step_match(&matches, Some(0), 0, false, false), None);
        assert_eq!(step_match(&matches, Some(0), 0, false, true), Some(2));
        assert_eq!(step_match(&matches, None, 5, false, false), Some(2));
        assert_eq!(step_match(&[], None, 0, true, true), None);
    }

    #[test]
    fn replace_all_text_replaces_in_one_pass() {
        let (text, count) = replace_all_text("foo foo", "foo", "barbar", true);
        assert_eq!((text.as_str(), count), ("barbar barbar", 2));
        // Replacement containing the query is not rescanned.
        let (text, count) = replace_all_text("a", "a", "aa", true);
        assert_eq!((text.as_str(), count), ("aa", 1));
        // No matches: unchanged, zero.
        let (text, count) = replace_all_text("abc", "z", "q", true);
        assert_eq!((text.as_str(), count), ("abc", 0));
        // Case-insensitive replaces every casing.
        let (text, count) = replace_all_text("Foo fOO", "foo", "x", false);
        assert_eq!((text.as_str(), count), ("x x", 2));
    }

    #[test]
    fn parse_goto_accepts_line_and_line_col() {
        assert_eq!(parse_goto("12"), Some((12, 1)));
        assert_eq!(parse_goto(" 12:5 "), Some((12, 5)));
        assert_eq!(parse_goto(""), None);
        assert_eq!(parse_goto("abc"), None);
        assert_eq!(parse_goto("0"), None);
        assert_eq!(parse_goto("3:0"), None);
        assert_eq!(parse_goto("3:"), None);
        assert_eq!(parse_goto("-4"), None);
    }

    #[test]
    fn goto_char_index_clamps_to_line_and_document() {
        let text = "ab\ncde\nf";
        assert_eq!(goto_char_index(text, 1, 1), 0);
        assert_eq!(goto_char_index(text, 1, 3), 2); // clamped before \n
        assert_eq!(goto_char_index(text, 2, 2), 4);
        assert_eq!(goto_char_index(text, 2, 99), 6); // end of line 2 body
        assert_eq!(goto_char_index(text, 3, 1), 7);
        assert_eq!(goto_char_index(text, 99, 1), 8); // doc end
        assert_eq!(goto_char_index("", 5, 5), 0);
        // Trailing newline: line past the end clamps to doc end.
        assert_eq!(goto_char_index("ab\n", 2, 1), 3);
        assert_eq!(goto_char_index("ab\n", 9, 3), 3);
    }
}
