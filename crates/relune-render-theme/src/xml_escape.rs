//! XML / HTML text and attribute escaping shared by SVG and HTML renderers.

/// Escapes `&`, `<`, `>`, `"`, and `'` for use in XML text nodes and HTML text content.
///
/// Characters that XML 1.0 forbids even as character references (C0 controls
/// other than tab, newline, and carriage return, plus U+FFFE and U+FFFF) are
/// replaced with U+FFFD so the output always parses as XML.
///
/// Single-pass scan avoids intermediate `String` allocations from chained `.replace()`.
#[must_use]
pub fn escape_xml_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        push_escaped_text(&mut out, ch);
    }
    out
}

/// Appends `ch` to `out` as [`escape_xml_text`] writes it.
fn push_escaped_text(out: &mut String, ch: char) {
    match ch {
        '&' => out.push_str("&amp;"),
        '<' => out.push_str("&lt;"),
        '>' => out.push_str("&gt;"),
        '"' => out.push_str("&quot;"),
        '\'' => out.push_str("&#39;"),
        ch if is_forbidden_in_xml(ch) => out.push(char::REPLACEMENT_CHARACTER),
        _ => out.push(ch),
    }
}

/// Returns whether `ch` falls outside the XML 1.0 `Char` production.
const fn is_forbidden_in_xml(ch: char) -> bool {
    matches!(ch, '\0'..='\u{8}' | '\u{b}' | '\u{c}' | '\u{e}'..='\u{1f}' | '\u{fffe}' | '\u{ffff}')
}

/// Escapes special characters for use in XML / HTML attribute values.
///
/// On top of [`escape_xml_text`], tab, newline, and carriage return become
/// character references. An XML parser would otherwise turn them into spaces
/// through attribute-value normalization, and code that re-indents markup by
/// line would rewrite the value, so an ID such as `data-table-id` would no
/// longer match the identifier it names.
#[must_use]
pub fn escape_xml_attribute(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\t' => out.push_str("&#9;"),
            '\n' => out.push_str("&#10;"),
            '\r' => out.push_str("&#13;"),
            ch => push_escaped_text(&mut out, ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_text_content() {
        let input = "<script>alert('xss')</script>";
        assert_eq!(
            escape_xml_text(input),
            "&lt;script&gt;alert(&#39;xss&#39;)&lt;/script&gt;"
        );
    }

    #[test]
    fn replaces_characters_forbidden_in_xml() {
        assert_eq!(
            escape_xml_text("a\u{0}b\u{8}c\u{b}d\u{1f}e\u{fffe}f"),
            "a\u{fffd}b\u{fffd}c\u{fffd}d\u{fffd}e\u{fffd}f"
        );
        assert_eq!(escape_xml_attribute("x\u{1}"), "x\u{fffd}");
    }

    #[test]
    fn keeps_whitespace_controls_and_other_characters() {
        let input = "tab\there\nline\r\u{7f}\u{85}\u{fffd}\u{10000}";
        assert_eq!(escape_xml_text(input), input);
    }

    #[test]
    fn escapes_whitespace_controls_in_attributes() {
        assert_eq!(
            escape_xml_attribute("tab\there\nline\r\n"),
            "tab&#9;here&#10;line&#13;&#10;"
        );
    }

    #[test]
    fn escapes_attribute_content() {
        let input = r#"" onload="alert('xss')"#;
        assert_eq!(
            escape_xml_attribute(input),
            "&quot; onload=&quot;alert(&#39;xss&#39;)"
        );
    }

    #[test]
    fn escapes_each_markup_character() {
        for (input, expected) in [
            ("a & b", "a &amp; b"),
            ("a < b", "a &lt; b"),
            ("a > b", "a &gt; b"),
            (r#"a "b""#, "a &quot;b&quot;"),
            ("a 'b'", "a &#39;b&#39;"),
            // An existing entity is escaped again rather than passed through.
            ("&lt;", "&amp;lt;"),
        ] {
            assert_eq!(escape_xml_text(input), expected, "{input}");
            assert_eq!(escape_xml_attribute(input), expected, "{input}");
        }
    }

    mod properties {
        use super::*;
        use proptest::prelude::*;
        use proptest::sample::select;

        /// Mixes markup and control characters into arbitrary text.
        fn text() -> impl Strategy<Value = String> {
            prop::collection::vec(
                prop_oneof![
                    select(
                        &[
                            '&', '<', '>', '"', '\'', ';', '#', '\t', '\n', '\r', '\0', '\u{1f}',
                            '\u{fffe}', '\u{ffff}'
                        ][..]
                    ),
                    any::<char>(),
                ],
                0..32,
            )
            .prop_map(|chars| chars.into_iter().collect())
        }

        /// What an XML parser reads back from escaped text: forbidden
        /// characters are replaced, then line ends are normalized to `\n`.
        fn parsed_text(input: &str) -> String {
            input
                .chars()
                .map(|ch| {
                    if is_forbidden_in_xml(ch) {
                        char::REPLACEMENT_CHARACTER
                    } else {
                        ch
                    }
                })
                .collect::<String>()
                .replace("\r\n", "\n")
                .replace('\r', "\n")
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(256))]

            #[test]
            fn escaped_text_parses_back_to_the_input(input in text()) {
                let xml = format!("<t>{}</t>", escape_xml_text(&input));
                let document = roxmltree::Document::parse(&xml)
                    .map_err(|error| TestCaseError::fail(format!("{xml:?}: {error}")))?;
                let element = document.root_element();
                prop_assert!(element.children().all(|child| child.is_text()), "{xml:?}");
                // roxmltree leaves a `\r` before an entity reference as is, so
                // line ends are normalized on the parsed side too.
                let text: String = element.children().filter_map(|child| child.text()).collect();
                prop_assert_eq!(parsed_text(&text), parsed_text(&input));
            }

            #[test]
            fn escaped_attributes_parse_back_to_the_input(input in text()) {
                let escaped = escape_xml_attribute(&input);
                // Whitespace controls are character references, so neither
                // line-end nor attribute-value normalization applies.
                let expected: String = input
                    .chars()
                    .map(|ch| if is_forbidden_in_xml(ch) { char::REPLACEMENT_CHARACTER } else { ch })
                    .collect();
                for quote in ['"', '\''] {
                    let xml = format!("<t a={quote}{escaped}{quote}/>");
                    let document = roxmltree::Document::parse(&xml)
                        .map_err(|error| TestCaseError::fail(format!("{xml:?}: {error}")))?;
                    prop_assert_eq!(document.root_element().attribute("a"), Some(expected.as_str()));
                }
            }
        }
    }
}
