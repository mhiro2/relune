//! Glob matching for table-name patterns.
//!
//! Supported syntax:
//! - `*` matches any sequence of characters (including none)
//! - `?` matches exactly one character
//! - `[abc]`, `[a-z]` match one character from the set; `[!abc]` or `[^abc]`
//!   negate it, a leading `]` is taken literally, and a reversed range such
//!   as `[z-a]` matches nothing
//! - `\` escapes the next character so that it matches literally
//!
//! An unterminated `[` is treated as a literal `[`. Matching is
//! case-sensitive and `.` has no special meaning, so `*` also spans schema
//! separators.

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Literal(char),
    AnyChar,
    AnySequence,
    Class {
        negated: bool,
        ranges: Vec<(char, char)>,
    },
}

impl Token {
    fn matches(&self, c: char) -> bool {
        match self {
            Self::Literal(expected) => *expected == c,
            Self::AnyChar => true,
            Self::AnySequence => unreachable!("`*` is handled by the matcher loop"),
            Self::Class { negated, ranges } => {
                ranges.iter().any(|&(lo, hi)| (lo..=hi).contains(&c)) != *negated
            }
        }
    }
}

fn tokenize(pattern: &str) -> Vec<Token> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut tokens = Vec::with_capacity(chars.len());
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' => {
                // Collapse runs of `*`; they are equivalent to a single one.
                if tokens.last() != Some(&Token::AnySequence) {
                    tokens.push(Token::AnySequence);
                }
                i += 1;
            }
            '?' => {
                tokens.push(Token::AnyChar);
                i += 1;
            }
            '\\' if i + 1 < chars.len() => {
                tokens.push(Token::Literal(chars[i + 1]));
                i += 2;
            }
            '[' => {
                if let Some((token, next)) = parse_class(&chars, i + 1) {
                    tokens.push(token);
                    i = next;
                } else {
                    tokens.push(Token::Literal('['));
                    i += 1;
                }
            }
            c => {
                tokens.push(Token::Literal(c));
                i += 1;
            }
        }
    }
    tokens
}

/// Parse a bracket expression whose body starts at `start` (just after `[`).
/// Returns the class token and the index after the closing `]`, or `None`
/// when the bracket is never closed.
fn parse_class(chars: &[char], start: usize) -> Option<(Token, usize)> {
    let mut i = start;
    let negated = matches!(chars.get(i), Some('!' | '^'));
    if negated {
        i += 1;
    }
    let body_start = i;
    let mut ranges = Vec::new();
    loop {
        let c = *chars.get(i)?;
        if c == ']' && i > body_start {
            return Some((Token::Class { negated, ranges }, i + 1));
        }
        let lo = if c == '\\' {
            i += 1;
            *chars.get(i)?
        } else {
            c
        };
        i += 1;
        if chars.get(i) == Some(&'-') && chars.get(i + 1).is_some_and(|&next| next != ']') {
            let hi = if chars[i + 1] == '\\' {
                i += 1;
                *chars.get(i + 1)?
            } else {
                chars[i + 1]
            };
            i += 2;
            // A reversed range such as `[z-a]` is empty, as in POSIX globs.
            ranges.push((lo, hi));
        } else {
            ranges.push((lo, lo));
        }
    }
}

/// Returns `true` when `value` matches the glob `pattern` in full.
#[must_use]
pub fn glob_match(pattern: &str, value: &str) -> bool {
    let tokens = tokenize(pattern);
    let chars: Vec<char> = value.chars().collect();

    let (mut t, mut v) = (0, 0);
    // Position of the most recent `*` and the value index it resumes from.
    let mut backtrack: Option<(usize, usize)> = None;
    while v < chars.len() {
        match tokens.get(t) {
            Some(Token::AnySequence) => {
                backtrack = Some((t, v));
                t += 1;
            }
            Some(token) if token.matches(chars[v]) => {
                t += 1;
                v += 1;
            }
            _ => {
                let Some((star, resume)) = backtrack else {
                    return false;
                };
                t = star + 1;
                v = resume + 1;
                backtrack = Some((star, resume + 1));
            }
        }
    }
    tokens[t..].iter().all(|token| *token == Token::AnySequence)
}

/// Returns `true` when any pattern matches either the schema-qualified name
/// or the bare table name.
#[must_use]
pub fn matches_table_pattern(patterns: &[String], qualified_name: &str, name: &str) -> bool {
    patterns
        .iter()
        .any(|pattern| glob_match(pattern, qualified_name) || glob_match(pattern, name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_and_star() {
        assert!(glob_match("users", "users"));
        assert!(!glob_match("users", "users_archive"));
        assert!(glob_match("*", ""));
        assert!(glob_match("*", "anything"));
        assert!(glob_match("audit_*", "audit_log"));
        assert!(glob_match("*_log", "audit_log"));
        assert!(glob_match("*user*", "my_user_table"));
        assert!(glob_match("**", "x"));
    }

    #[test]
    fn star_in_the_middle() {
        assert!(glob_match("foo*bar", "foobar"));
        assert!(glob_match("foo*bar", "foo_x_bar"));
        assert!(!glob_match("foo*bar", "foo_x_baz"));
        assert!(glob_match("a*b*c", "a_b_b_c"));
        assert!(!glob_match("a*b*c", "a_c_b"));
        assert!(glob_match("public.*", "public.users"));
    }

    #[test]
    fn question_mark() {
        assert!(glob_match("log_202?", "log_2024"));
        assert!(!glob_match("log_202?", "log_202"));
        assert!(!glob_match("log_202?", "log_20245"));
    }

    #[test]
    fn character_classes() {
        assert!(glob_match("log_[0-9]", "log_7"));
        assert!(!glob_match("log_[0-9]", "log_x"));
        assert!(glob_match("t[abc]", "tb"));
        assert!(glob_match("t[!abc]", "td"));
        assert!(!glob_match("t[^abc]", "ta"));
        assert!(glob_match("[]]", "]"));
        assert!(glob_match("[a-]", "-"));
        assert!(!glob_match("[9-0]", "5"));
        assert!(glob_match("[9-0x]", "x"));
    }

    #[test]
    fn escapes_and_literal_brackets() {
        assert!(glob_match(r"a\*b", "a*b"));
        assert!(!glob_match(r"a\*b", "axb"));
        assert!(glob_match(r"a\?", "a?"));
        assert!(glob_match(r"[\]]", "]"));
        assert!(glob_match("a[b", "a[b"));
        assert!(glob_match("trailing\\", "trailing\\"));
    }

    #[test]
    fn multibyte_characters() {
        assert!(glob_match("ユーザー_?", "ユーザー_1"));
        assert!(glob_match("*テスト", "結合テスト"));
    }

    #[test]
    fn table_pattern_checks_qualified_and_bare_names() {
        let patterns = vec!["audit_*".to_string(), "public.tmp_?".to_string()];
        assert!(matches_table_pattern(
            &patterns,
            "app.audit_log",
            "audit_log"
        ));
        assert!(matches_table_pattern(&patterns, "public.tmp_1", "tmp_1"));
        assert!(!matches_table_pattern(&patterns, "app.tmp_1", "tmp_1"));
        assert!(!matches_table_pattern(&[], "users", "users"));
    }

    mod properties {
        use super::*;
        use proptest::prelude::*;
        use proptest::sample::select;

        /// A small alphabet full of glob metacharacters, so generated values
        /// and literals collide with pattern syntax.
        const ALPHABET: &[char] = &['a', 'b', 'c', '*', '?', '[', ']', '-', '!', '^', '\\', 'é'];

        /// One element of a pattern, written independently of the tokenizer.
        #[derive(Debug, Clone)]
        enum Piece {
            Literal(char),
            AnyChar,
            AnySequence,
            Class {
                negated: bool,
                ranges: Vec<(char, char)>,
            },
        }

        impl Piece {
            fn render(&self, out: &mut String) {
                // Escaping every metacharacter keeps the rendering unambiguous.
                let push_literal = |out: &mut String, c: char| {
                    if matches!(c, '*' | '?' | '[' | ']' | '-' | '!' | '^' | '\\') {
                        out.push('\\');
                    }
                    out.push(c);
                };
                match self {
                    Self::Literal(c) => push_literal(out, *c),
                    Self::AnyChar => out.push('?'),
                    Self::AnySequence => out.push('*'),
                    Self::Class { negated, ranges } => {
                        out.push('[');
                        if *negated {
                            out.push('!');
                        }
                        for &(lo, hi) in ranges {
                            push_literal(out, lo);
                            if lo != hi {
                                out.push('-');
                                push_literal(out, hi);
                            }
                        }
                        out.push(']');
                    }
                }
            }

            fn matches(&self, c: char) -> bool {
                match self {
                    Self::Literal(expected) => *expected == c,
                    Self::AnyChar => true,
                    Self::AnySequence => unreachable!("handled by the oracle"),
                    Self::Class { negated, ranges } => {
                        ranges.iter().any(|&(lo, hi)| lo <= c && c <= hi) != *negated
                    }
                }
            }
        }

        fn piece() -> impl Strategy<Value = Piece> {
            let character = || select(ALPHABET);
            prop_oneof![
                4 => character().prop_map(Piece::Literal),
                1 => Just(Piece::AnyChar),
                2 => Just(Piece::AnySequence),
                2 => (any::<bool>(), prop::collection::vec((character(), character()), 1..3))
                    .prop_map(|(negated, ranges)| Piece::Class { negated, ranges }),
            ]
        }

        fn value() -> impl Strategy<Value = Vec<char>> {
            prop::collection::vec(select(ALPHABET), 0..8)
        }

        /// Plain recursive matcher, exponential but obviously correct.
        fn oracle(pieces: &[Piece], value: &[char]) -> bool {
            match pieces.split_first() {
                None => value.is_empty(),
                Some((Piece::AnySequence, rest)) => {
                    (0..=value.len()).any(|skip| oracle(rest, &value[skip..]))
                }
                Some((piece, rest)) => value
                    .split_first()
                    .is_some_and(|(c, tail)| piece.matches(*c) && oracle(rest, tail)),
            }
        }

        /// Builds a value the pieces must match, picking from `choices`.
        fn matching_value(pieces: &[Piece], choices: &[char]) -> Option<String> {
            let mut out = String::new();
            for (i, piece) in pieces.iter().enumerate() {
                let pick = choices[i % choices.len()];
                match piece {
                    Piece::AnySequence => {}
                    Piece::Literal(c) => out.push(*c),
                    Piece::AnyChar => out.push(pick),
                    Piece::Class { .. } => {
                        out.push(ALPHABET.iter().copied().find(|&c| piece.matches(c))?);
                    }
                }
            }
            Some(out)
        }

        fn render(pieces: &[Piece]) -> String {
            let mut pattern = String::new();
            for piece in pieces {
                piece.render(&mut pattern);
            }
            pattern
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(512))]

            #[test]
            fn glob_match_agrees_with_a_recursive_oracle(
                pieces in prop::collection::vec(piece(), 0..6),
                value in value(),
            ) {
                let pattern = render(&pieces);
                let text: String = value.iter().collect();
                prop_assert_eq!(glob_match(&pattern, &text), oracle(&pieces, &value), "{} vs {}", pattern, text);
            }

            #[test]
            fn glob_match_accepts_values_built_from_the_pattern(
                pieces in prop::collection::vec(piece(), 0..6),
                choices in prop::collection::vec(select(ALPHABET), 1..4),
            ) {
                let pattern = render(&pieces);
                if let Some(text) = matching_value(&pieces, &choices) {
                    prop_assert!(glob_match(&pattern, &text), "{pattern} should match {text}");
                }
            }

            #[test]
            fn escaped_literals_match_only_themselves(value in value(), other in value()) {
                let pattern = render(&value.iter().copied().map(Piece::Literal).collect::<Vec<_>>());
                let value: String = value.into_iter().collect();
                let other: String = other.into_iter().collect();
                prop_assert!(glob_match(&pattern, &value));
                prop_assert_eq!(glob_match(&pattern, &other), value == other);
            }
        }
    }
}
