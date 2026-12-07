//! Context-aware escaping helpers for Markdown output.
//!
//! Schema identifiers, comments, and review messages are user-controlled, so
//! every value embedded in generated Markdown must go through the helper that
//! matches its context. Otherwise a `|`, a newline, a backtick run, or raw HTML
//! can break table rows, close code fences, or spoof report structure.

use std::borrow::Cow;

/// ASCII punctuation that can start inline Markdown or HTML constructs.
const INLINE_SPECIAL: &[char] = &[
    '\\', '`', '*', '_', '[', ']', '<', '>', '#', '|', '!', '~', '&',
];

/// Escape free-form text for use in an inline context (paragraph, list item,
/// heading, or table cell).
///
/// Line breaks and other control characters collapse into a single space so
/// the value stays on one line, and punctuation that could open emphasis,
/// links, HTML, or table cells is backslash-escaped. Intraword underscores
/// cannot open emphasis in GFM, so `snake_case` identifiers stay readable.
pub fn text(value: &str) -> String {
    let flat = single_line(value);
    let chars: Vec<char> = flat.trim().chars().collect();
    let mut out = String::with_capacity(chars.len());
    for (i, &c) in chars.iter().enumerate() {
        let intraword_underscore = c == '_'
            && i > 0
            && chars[i - 1].is_alphanumeric()
            && chars.get(i + 1).is_some_and(|n| n.is_alphanumeric());
        if INLINE_SPECIAL.contains(&c) && !intraword_underscore {
            out.push('\\');
        }
        out.push(c);
    }
    escape_block_start(out)
}

/// Render a value as an inline code span.
///
/// The delimiter is one backtick longer than the longest backtick run in the
/// value, so the content cannot terminate the span early. Empty values fall
/// back to an empty `<code>` element because Markdown has no empty code span.
pub fn code(value: &str) -> String {
    let flat = single_line(value);
    if flat.is_empty() {
        return "<code></code>".to_string();
    }
    let fence = "`".repeat(max_backtick_run(&flat) + 1);
    // CommonMark strips one leading and trailing space when both are present
    // (unless the content is all spaces), so pad whenever the content touches
    // the delimiter with a backtick or space.
    let all_spaces = flat.chars().all(|c| c == ' ');
    let needs_padding = !all_spaces && (flat.starts_with(['`', ' ']) || flat.ends_with(['`', ' ']));
    let pad = if needs_padding { " " } else { "" };
    format!("{fence}{pad}{flat}{pad}{fence}")
}

/// Render a fenced code block whose fence is longer than any backtick run in
/// the body, so the body cannot close the block early.
pub fn fenced_code(info: &str, body: &str) -> String {
    let body: String = body
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect();
    let body = body.trim_end_matches('\n');
    let fence = "`".repeat(max_backtick_run(body).max(2) + 1);
    format!("{fence}{info}\n{body}\n{fence}")
}

/// Escape a value for use inside raw HTML (e.g. `<summary><code>…</code>`).
pub fn html(value: &str) -> String {
    let flat = single_line(value);
    let mut out = String::with_capacity(flat.len());
    for c in flat.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
    out
}

/// Replace line breaks and other control characters with a single space.
fn single_line(value: &str) -> Cow<'_, str> {
    if !value.chars().any(char::is_control) {
        return Cow::Borrowed(value);
    }
    let mut out = String::with_capacity(value.len());
    let mut last_was_space = false;
    for c in value.chars() {
        if c.is_control() {
            if !last_was_space {
                out.push(' ');
            }
            last_was_space = true;
        } else {
            out.push(c);
            last_was_space = c == ' ';
        }
    }
    Cow::Owned(out)
}

/// Escape a leading marker that would turn the text into a list item, block
/// quote, or setext heading underline when it starts a line.
fn escape_block_start(mut out: String) -> String {
    if out.starts_with(['-', '+', '=']) {
        out.insert(0, '\\');
        return out;
    }
    let digits = out.chars().take_while(char::is_ascii_digit).count();
    if digits > 0 && out[digits..].starts_with(['.', ')']) {
        out.insert(digits, '\\');
    }
    out
}

fn max_backtick_run(value: &str) -> usize {
    value.split(|c| c != '`').map(str::len).max().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_escapes_inline_markup_and_flattens_lines() {
        assert_eq!(
            text("a|b\n# not *heading* <b>&</b>"),
            r"a\|b \# not \*heading\* \<b\>\&\</b\>"
        );
        assert_eq!(text("C:\\path"), r"C:\\path");
        assert_eq!(text("line1\r\n\r\nline2"), "line1 line2");
        assert_eq!(text("user_id _x_ a__b"), r"user_id \_x\_ a\_\_b");
    }

    #[test]
    fn text_escapes_block_markers_at_start() {
        assert_eq!(text("- item"), r"\- item");
        assert_eq!(text("=== "), r"\===");
        assert_eq!(text("12. item"), r"12\. item");
        assert_eq!(text("3) item"), r"3\) item");
        assert_eq!(text("> quote"), r"\> quote");
        assert_eq!(text("v1. release"), "v1. release");
    }

    #[test]
    fn code_uses_delimiter_longer_than_content_runs() {
        assert_eq!(code("users"), "`users`");
        assert_eq!(code("a`b"), "``a`b``");
        assert_eq!(code("a``b`"), "``` a``b` ```");
        assert_eq!(code("x\ny"), "`x y`");
        assert_eq!(code(" a"), "`  a `");
        assert_eq!(code("  "), "`  `");
        assert_eq!(code(""), "<code></code>");
    }

    #[test]
    fn fenced_code_outgrows_backtick_runs_in_body() {
        assert_eq!(fenced_code("sql", "SELECT 1"), "```sql\nSELECT 1\n```");
        assert_eq!(
            fenced_code("sql", "SELECT '```'\n````\n"),
            "`````sql\nSELECT '```'\n````\n`````"
        );
        assert_eq!(fenced_code("", "a\r\nb\u{7}"), "```\na\nb\n```");
    }

    #[test]
    fn html_escapes_special_chars() {
        assert_eq!(
            html("<a href=\"x\">&</a>\n"),
            "&lt;a href=&quot;x&quot;&gt;&amp;&lt;/a&gt; "
        );
    }

    mod properties {
        use super::*;
        use proptest::prelude::*;
        use proptest::sample::select;

        /// Mixes Markdown punctuation, block markers, and line breaks into
        /// arbitrary text.
        fn markdown_text() -> impl Strategy<Value = String> {
            prop::collection::vec(
                prop_oneof![
                    3 => select(INLINE_SPECIAL),
                    3 => select(&['a', 'Z', '1', '-', '+', '=', '.', ')', ' ', '\n', '\r', '\t', '\u{7}', 'é'][..]),
                    1 => any::<char>(),
                ],
                0..24,
            )
            .prop_map(|chars| chars.into_iter().collect())
        }

        /// Undoes backslash escapes, flagging which characters were escaped.
        fn unescape(escaped: &str) -> Vec<(char, bool)> {
            let mut chars = escaped.chars();
            let mut decoded = Vec::new();
            while let Some(c) = chars.next() {
                if c == '\\' {
                    decoded.push((chars.next().expect("no dangling backslash"), true));
                } else {
                    decoded.push((c, false));
                }
            }
            decoded
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(256))]

            #[test]
            fn text_stays_inline_and_unescapes_to_the_input(value in markdown_text()) {
                let escaped = text(&value);
                prop_assert!(!escaped.chars().any(char::is_control), "{escaped:?}");

                let decoded = unescape(&escaped);
                let plain: String = decoded.iter().map(|&(c, _)| c).collect();
                let flat = single_line(&value);
                prop_assert_eq!(plain.as_str(), flat.trim());

                let is_alphanumeric_at =
                    |i: Option<usize>| i.and_then(|i| decoded.get(i)).is_some_and(|&(c, _)| c.is_alphanumeric());
                for (i, &(c, was_escaped)) in decoded.iter().enumerate() {
                    let intraword_underscore = c == '_'
                        && is_alphanumeric_at(i.checked_sub(1))
                        && is_alphanumeric_at(Some(i + 1));
                    prop_assert!(
                        was_escaped || !INLINE_SPECIAL.contains(&c) || intraword_underscore,
                        "unescaped {c:?} in {escaped:?}"
                    );
                }

                // Nothing may start a list item, block quote, or setext underline.
                if let Some(&(first, was_escaped)) = decoded.first() {
                    prop_assert!(was_escaped || !matches!(first, '-' | '+' | '='), "{escaped:?}");
                }
                let digits = decoded.iter().take_while(|&&(c, escaped)| !escaped && c.is_ascii_digit()).count();
                if digits > 0 && let Some(&(marker, was_escaped)) = decoded.get(digits) {
                    prop_assert!(was_escaped || !matches!(marker, '.' | ')'), "{escaped:?}");
                }
            }

            #[test]
            fn code_span_holds_exactly_the_flattened_value(value in markdown_text()) {
                let span = code(&value);
                let flat = single_line(&value);
                if flat.is_empty() {
                    prop_assert_eq!(span, "<code></code>");
                    return Ok(());
                }
                prop_assert!(!span.contains(['\n', '\r']), "{span:?}");

                // Decode as CommonMark does: the opening run is closed only by
                // a run of the same length, then one padding space is removed
                // from each side unless the content is all spaces.
                let fence_len = span.chars().take_while(|&c| c == '`').count();
                let content = &span[fence_len..span.len() - fence_len];
                prop_assert_eq!(&span[span.len() - fence_len..], "`".repeat(fence_len));
                prop_assert!(max_backtick_run(content) < fence_len, "{span:?}");
                prop_assert!(!content.starts_with('`') && !content.ends_with('`'), "{span:?}");
                let content = if content.len() >= 2
                    && content.starts_with(' ')
                    && content.ends_with(' ')
                    && !content.chars().all(|c| c == ' ')
                {
                    &content[1..content.len() - 1]
                } else {
                    content
                };
                prop_assert_eq!(content, flat.as_ref());
            }

            #[test]
            fn fenced_code_body_cannot_close_the_fence(
                info in "[a-z]{0,5}",
                body in markdown_text(),
            ) {
                let block = fenced_code(&info, &body);
                let lines: Vec<&str> = block.split('\n').collect();
                prop_assert!(lines.len() >= 3, "{block:?}");

                let fence = lines[lines.len() - 1];
                prop_assert!(fence.len() >= 3 && fence.chars().all(|c| c == '`'), "{block:?}");
                prop_assert_eq!(lines[0], format!("{fence}{info}"));
                let interior = lines[1..lines.len() - 1].join("\n");
                prop_assert!(!interior.contains(fence), "{block:?}");
                prop_assert!(
                    !interior.chars().any(|c| c.is_control() && c != '\n' && c != '\t'),
                    "{block:?}"
                );
                if !body.chars().any(|c| c.is_control() && c != '\n' && c != '\t') {
                    prop_assert_eq!(interior, body.trim_end_matches('\n'));
                }
            }

            #[test]
            fn html_escapes_markup_and_decodes_to_the_flattened_value(value in markdown_text()) {
                let escaped = html(&value);
                prop_assert!(!escaped.contains(['<', '>', '"']), "{escaped:?}");
                prop_assert!(!escaped.chars().any(char::is_control), "{escaped:?}");
                let decoded = escaped
                    .replace("&lt;", "<")
                    .replace("&gt;", ">")
                    .replace("&quot;", "\"")
                    .replace("&amp;", "&");
                prop_assert_eq!(decoded, single_line(&value));
            }
        }
    }
}
