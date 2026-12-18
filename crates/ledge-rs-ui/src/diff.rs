//! Git-style unified diffs of text files.

use maud::{Markup, html};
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

/// Lines added and removed.
pub(crate) fn stats(old: &str, new: &str) -> (usize, usize) {
    let d = TextDiff::from_lines(old, new);
    d.iter_all_changes()
        .fold((0, 0), |(a, r), c| match c.tag() {
            ChangeTag::Insert => (a + 1, r),
            ChangeTag::Delete => (a, r + 1),
            ChangeTag::Equal => (a, r),
        })
}

/// A unified diff (3 lines of context) as an HTML table.
pub(crate) fn unified(old: &str, new: &str) -> Markup {
    let d = TextDiff::from_lines(old, new);
    let groups = d.grouped_ops(3);
    html! {
        @if groups.is_empty() {
            div.empty { "No textual changes." }
        } @else {
            table.diff {
                @for group in &groups {
                    @let first = &group[0];
                    @let last = &group[group.len() - 1];
                    @let (o, n) = (first.old_range().start, first.new_range().start);
                    tr.hunk { td colspan="4" {
                        "@@ -" (o + 1) "," (last.old_range().end - o)
                        " +" (n + 1) "," (last.new_range().end - n) " @@"
                    } }
                    @for op in group {
                        @for c in d.iter_changes(op) {
                            @let (class, sign) = match c.tag() {
                                ChangeTag::Insert => ("add", "+"),
                                ChangeTag::Delete => ("del", "-"),
                                ChangeTag::Equal => ("ctx", " "),
                            };
                            tr class=(class) {
                                td.ln { @if let Some(i) = c.old_index() { (i + 1) } }
                                td.ln { @if let Some(i) = c.new_index() { (i + 1) } }
                                td.sign { (sign) }
                                td { (c.value().trim_end_matches(['\n', '\r'])) }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_and_renders_changes() {
        let old = "a\nb\nc\n";
        let new = "a\nc\nd\n";
        assert_eq!(stats(old, new), (1, 1));
        let html = unified(old, new).into_string();
        assert!(html.contains("@@ -1,3 +1,3 @@"));
        assert!(html.contains(r#"<tr class="del">"#));
        assert!(html.contains(r#"<tr class="add">"#));
    }

    #[test]
    fn binary_is_not_text() {
        assert!(as_text(b"\x00\x01").is_none());
        assert!(as_text(&[0xff, 0xfe]).is_none());
        assert_eq!(as_text(b"x,y\n"), Some("x,y\n"));
    }
}
