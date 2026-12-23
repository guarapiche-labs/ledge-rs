//! Git-style unified diffs of text files, bounded in time and size (#282).

use std::time::Instant;

use maud::{Html, html};
use similar::{ChangeTag, TextDiff};

/// Largest file rendered as text (bigger files show a summary).
pub(crate) const MAX_TEXT: usize = 2 * 1024 * 1024;

/// `Some(text)` if `bytes` look like UTF-8 text small enough to render.
pub(crate) fn as_text(bytes: &[u8]) -> Option<&str> {
    if bytes.len() > MAX_TEXT || bytes.contains(&0) {
        return None;
    }
    std::str::from_utf8(bytes).ok()
}

/// `Some(text)` if `bytes`, the start of a longer file, look like UTF-8 text.
/// A character cut off at the end is dropped.
pub(crate) fn as_text_prefix(bytes: &[u8]) -> Option<&str> {
    if bytes.contains(&0) {
        return None;
    }
    match std::str::from_utf8(bytes) {
        Ok(t) => Some(t),
        // only an incomplete character at the very end
        Err(e) if e.error_len().is_none() => std::str::from_utf8(&bytes[..e.valid_up_to()]).ok(),
        Err(_) => None,
    }
}

/// A unified diff: its counts, and its HTML with at most a given number of
/// lines.
pub(crate) struct Unified {
    pub(crate) html: Html,
    /// Lines added and removed (approximate if the deadline was reached).
    pub(crate) plus: usize,
    pub(crate) minus: usize,
    /// Lines rendered, context included.
    pub(crate) lines: usize,
}

enum Row<'a> {
    Hunk(String),
    Line {
        class: &'static str,
        sign: &'static str,
        old: Option<usize>,
        new: Option<usize>,
        text: &'a str,
    },
}

/// A unified diff (3 lines of context) as an HTML table, computed once. Past
/// `deadline`, the diff algorithm gives up and approximates (a correct but
/// longer diff); at most `max_lines` lines are rendered, then a note says
/// the diff was truncated.
pub(crate) fn unified(old: &str, new: &str, deadline: Instant, max_lines: usize) -> Unified {
    let d = TextDiff::configure()
        .deadline(deadline)
        .diff_lines(old, new);
    let (plus, minus) = d
        .iter_all_changes()
        .fold((0, 0), |(a, r), c| match c.tag() {
            ChangeTag::Insert => (a + 1, r),
            ChangeTag::Delete => (a, r + 1),
            ChangeTag::Equal => (a, r),
        });
    let groups = d.grouped_ops(3);
    let mut rows = Vec::new();
    let mut lines = 0;
    let mut truncated = false;
    'groups: for group in &groups {
        if lines == max_lines {
            truncated = true;
            break;
        }
        let first = &group[0];
        let last = &group[group.len() - 1];
        let (o, n) = (first.old_range().start, first.new_range().start);
        rows.push(Row::Hunk(format!(
            "@@ -{},{} +{},{} @@",
            o + 1,
            last.old_range().end - o,
            n + 1,
            last.new_range().end - n
        )));
        for op in group {
            for c in d.iter_changes(op) {
                if lines == max_lines {
                    truncated = true;
                    break 'groups;
                }
                lines += 1;
                let (class, sign) = match c.tag() {
                    ChangeTag::Insert => ("add", "+"),
                    ChangeTag::Delete => ("del", "-"),
                    ChangeTag::Equal => ("ctx", " "),
                };
                rows.push(Row::Line {
                    class,
                    sign,
                    old: c.old_index(),
                    new: c.new_index(),
                    text: c.value().trim_end_matches(['\n', '\r']),
                });
            }
        }
    }
    let html = html! {
        @if groups.is_empty() {
            div.empty { "No textual changes." }
        } @else {
            @if !rows.is_empty() { table.diff {
                @for row in &rows {
                    @match row {
                        Row::Hunk(h) => tr.hunk { td colspan="4" { (h) } },
                        Row::Line { class, sign, old, new, text } => tr class=(class) {
                            td.ln { @if let Some(i) = old { (i + 1) } }
                            td.ln { @if let Some(i) = new { (i + 1) } }
                            td.sign { (sign) }
                            td { (text) }
                        },
                    }
                }
            } }
            @if truncated && lines == 0 {
                div.empty { "Diff not shown: this page already shows as many lines as it can (+" (plus) " −" (minus) " here). View or download the file." }
            } @else if truncated {
                div.empty { "Diff truncated after " (lines) " lines (+" (plus) " −" (minus) " in total). View or download the file for the rest." }
            }
        }
    };
    Unified {
        html,
        plus,
        minus,
        lines,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;
    use std::time::Duration;

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(5)
    }

    #[test]
    fn counts_and_renders_changes() {
        let old = "a\nb\nc\n";
        let new = "a\nc\nd\n";
        let u = unified(old, new, soon(), 100);
        assert_eq!((u.plus, u.minus), (1, 1));
        let html = u.html.into_string();
        assert!(html.contains("@@ -1,3 +1,3 @@"));
        assert!(html.contains(r#"<tr class="del">"#));
        assert!(html.contains(r#"<tr class="add">"#));
        assert!(!html.contains("truncated"));
    }

    #[test]
    fn rendering_stops_at_the_line_budget() {
        let lines = |p: &str| {
            (0..100).fold(String::new(), |mut s, i| {
                let _ = writeln!(s, "{p}{i}");
                s
            })
        };
        let (old, new) = (lines("a"), lines("b"));
        let u = unified(&old, &new, soon(), 10);
        assert_eq!((u.plus, u.minus), (100, 100), "counts cover the whole diff");
        assert_eq!(u.lines, 10);
        let html = u.html.into_string();
        assert_eq!(html.matches("<td class=\"sign\">").count(), 10);
        assert!(html.contains("Diff truncated after 10 lines (+100 −100 in total)"));
    }

    #[test]
    fn no_budget_left_renders_only_a_note() {
        let u = unified("a\n", "b\n", soon(), 0);
        assert_eq!((u.plus, u.minus, u.lines), (1, 1, 0));
        let html = u.html.into_string();
        assert!(!html.contains("<table"), "{html}");
        assert!(html.contains("Diff not shown"));
    }

    #[test]
    fn a_passed_deadline_still_gives_a_diff() {
        let old = "a\nb\nc\n";
        let new = "a\nc\nd\n";
        let u = unified(old, new, Instant::now(), 100);
        assert!(u.plus >= 1 && u.minus >= 1);
    }

    #[test]
    fn binary_is_not_text() {
        assert!(as_text(b"\x00\x01").is_none());
        assert!(as_text(&[0xff, 0xfe]).is_none());
        assert_eq!(as_text(b"x,y\n"), Some("x,y\n"));
    }

    #[test]
    fn a_prefix_may_end_inside_a_character() {
        let s = "añ".as_bytes(); // 'ñ' is two bytes
        assert_eq!(as_text_prefix(&s[..2]), Some("a"));
        assert_eq!(as_text_prefix(s), Some("añ"));
        assert!(as_text_prefix(b"a\x00").is_none());
        assert!(as_text_prefix(&[0xff, b'a']).is_none());
    }
}
