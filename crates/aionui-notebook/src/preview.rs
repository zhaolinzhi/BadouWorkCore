//! Derive a short plain-text preview from a Markdown note body.
//!
//! The preview is stored in the `notes.summary` column so the note list can
//! render a one-line excerpt without reading Markdown files on every request.
//!
//! This module is deliberately dependency-light: it uses plain string scanning
//! plus a single regex (for image syntax), no full Markdown parser. A preview
//! does not need one.

use std::sync::LazyLock;

use regex::Regex;

/// Maximum number of characters kept in a derived preview.
const PREVIEW_MAX_CHARS: usize = 20;

/// Matches a Markdown image: `![alt](url)`.
///
/// The alt text is a run of non-`]` characters and the URL is a run of
/// non-`)` characters, so both may contain spaces and most punctuation.
static IMAGE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"!\[[^\]]*\]\([^)]*\)").expect("valid image regex"));

/// Derive a plain-text preview from a Markdown body.
///
/// The result is at most 20 characters long and contains no Markdown syntax:
/// image syntax and leading block markers are removed, and whitespace runs
/// are collapsed to single spaces.
///
/// Returns `None` when the body contains nothing but markup (for example a
/// body that is only an image), because there is then no text to preview.
pub fn derive_summary(content: &str) -> Option<String> {
    let without_images = IMAGE_RE.replace_all(content, " ");

    let mut lines = Vec::new();
    for line in without_images.lines() {
        let stripped = strip_block_markers(line);
        let trimmed = stripped.trim();
        if trimmed.is_empty() {
            continue;
        }
        lines.push(trimmed);
    }

    let joined = lines.join(" ");
    let collapsed = collapse_whitespace(&joined);
    if collapsed.is_empty() {
        return None;
    }

    Some(collapsed.chars().take(PREVIEW_MAX_CHARS).collect())
}

/// Remove a leading Markdown block marker from a line.
///
/// Handles headings (`#`), block quotes (`>`), bullets (`-`, `*`, `+`) and
/// ordered-list markers (`1.`). A marker is only removed when it is followed
/// by whitespace or the end of the line, so `-5 degrees` and `*emphasis*`
/// survive untouched.
fn strip_block_markers(line: &str) -> &str {
    let mut rest = line.trim_start();

    loop {
        let without_marker = match rest.chars().next() {
            Some('#') => rest.trim_start_matches('#'),
            Some('>') => rest.trim_start_matches('>'),
            Some('-') => rest.trim_start_matches('-'),
            Some('*') => rest.trim_start_matches('*'),
            Some('+') => rest.trim_start_matches('+'),
            Some(c) if c.is_ascii_digit() => match strip_ordered_marker(rest) {
                Some(stripped) => stripped,
                None => return rest,
            },
            _ => return rest,
        };

        // The marker only counts as a marker when whitespace (or the end of
        // the line) follows it. `- item` is a bullet; `-5` is not.
        if !without_marker.is_empty() && !without_marker.starts_with(|c: char| c.is_whitespace()) {
            return rest;
        }
        rest = without_marker.trim_start();
    }
}

/// Remove a leading ordered-list marker such as `1.` or `12)`.
///
/// Returns the text after the marker, or `None` when the line does not start
/// with one.
fn strip_ordered_marker(line: &str) -> Option<&str> {
    let digits_end = line.find(|c: char| !c.is_ascii_digit())?;
    if digits_end == 0 {
        return None;
    }
    let rest = &line[digits_end..];
    rest.strip_prefix('.').or_else(|| rest.strip_prefix(')'))
}

/// Collapse every run of whitespace into a single space and trim the result.
fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            pending_space = !out.is_empty();
            continue;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_plain_text_is_returned_unchanged() {
        assert_eq!(derive_summary("Day 1 plan"), Some("Day 1 plan".to_string()));
    }

    #[test]
    fn long_text_is_truncated_to_twenty_characters() {
        let content = "abcdefghijklmnopqrstuvwxyz";
        let summary = derive_summary(content).expect("summary");
        assert_eq!(summary, "abcdefghijklmnopqrst");
        assert_eq!(summary.chars().count(), 20);
    }

    #[test]
    fn chinese_text_counts_characters_not_bytes() {
        // 21 Chinese characters, each 3 bytes in UTF-8.
        let content = "一二三四五六七八九十十一二三四五六七八九十";
        let summary = derive_summary(content).expect("summary");
        assert_eq!(summary.chars().count(), 20);
        assert_eq!(summary, "一二三四五六七八九十十一二三四五六七八九");
    }

    #[test]
    fn image_syntax_is_removed() {
        let summary = derive_summary("![cover](https://example.com/a.png)正文").expect("summary");
        assert_eq!(summary, "正文");
        assert!(!summary.contains("!["));
    }

    #[test]
    fn heading_marker_is_removed() {
        assert_eq!(derive_summary("# 标题"), Some("标题".to_string()));
        assert_eq!(derive_summary("## 标题"), Some("标题".to_string()));
    }

    #[test]
    fn list_markers_are_removed() {
        assert_eq!(derive_summary("- 第一项"), Some("第一项".to_string()));
        assert_eq!(derive_summary("* 第一项"), Some("第一项".to_string()));
        assert_eq!(derive_summary("1. 第一项"), Some("第一项".to_string()));
        assert_eq!(derive_summary("2) 第一项"), Some("第一项".to_string()));
    }

    #[test]
    fn block_quote_marker_is_removed() {
        assert_eq!(derive_summary("> 引用"), Some("引用".to_string()));
    }

    #[test]
    fn marker_without_following_whitespace_is_kept() {
        // `-5` is a negative number, not a bullet.
        assert_eq!(derive_summary("-5 度"), Some("-5 度".to_string()));
        // `*emphasis*` is emphasis, not a bullet.
        assert_eq!(derive_summary("*强调*"), Some("*强调*".to_string()));
    }

    #[test]
    fn whitespace_only_body_yields_none() {
        assert_eq!(derive_summary("   \n\t\n  "), None);
    }

    #[test]
    fn image_only_body_yields_none() {
        assert_eq!(derive_summary("![cover](https://example.com/a.png)"), None);
    }

    #[test]
    fn whitespace_runs_collapse_to_single_spaces() {
        assert_eq!(derive_summary("a    b\n\nc"), Some("a b c".to_string()));
    }

    #[test]
    fn empty_body_yields_none() {
        assert_eq!(derive_summary(""), None);
    }
}
