//! Connection URL helpers.

use std::ops::Range;

/// Masks credentials in a database URL for safe logging.
///
/// Replaces `user:password@` with `***:***@` and redacts secret query
/// parameters so that secrets are never emitted in tracing spans or log lines.
///
/// The authority is located before the query string is split off, so a raw
/// (unencoded) `?` or `#` inside the password cannot smuggle credentials past
/// the masker. The userinfo boundary is also detected fail-closed: an authority
/// that was truncated mid-`user:password` by a raw separator is still masked
/// (see [`userinfo_separator`]). Both the userinfo and the secret query values
/// are located in the original text and both are hidden; when the separator
/// falls inside a secret value, which a raw password can also look like, the
/// whole value is hidden so none of it surfaces as the host.
#[must_use]
pub fn mask_credentials(url: &str) -> String {
    let Some(scheme_end) = url.find("://") else {
        // No authority component (e.g. `sqlite:file.db?...`); only query
        // secrets are maskable.
        return mask_query_in_tail(&redact(url, &secret_value_ranges(url)));
    };
    let scheme = &url[..scheme_end];
    let rest = &url[scheme_end + 3..];
    let secrets = secret_value_ranges(rest);

    let Some(at) = userinfo_separator(rest) else {
        return format!("{scheme}://{}", mask_query_in_tail(&redact(rest, &secrets)));
    };

    let (hidden_value, host_start) = secrets
        .iter()
        .find(|value| value.contains(&at))
        .map_or(("", at + 1), |value| ("***", value.end));
    let after: Vec<Range<usize>> = secrets
        .iter()
        .filter(|value| value.start > at)
        .map(|value| value.start - host_start..value.end - host_start)
        .collect();
    let host_and_tail = redact(&rest[host_start..], &after);

    format!(
        "{scheme}://***:***@{hidden_value}{}",
        mask_query_in_tail(&host_and_tail)
    )
}

/// Locates the byte index of the `@` separating userinfo from host when the
/// authority carries credentials.
///
/// The authority normally terminates at the first `/`, `?`, or `#`, and an
/// `@` within it marks userinfo. A raw (unencoded) `/`, `?`, `#`, or `@` in
/// the password can truncate that span or split it early, so once the URL
/// looks credential-bearing the userinfo runs to the *last* `@`: either the
/// authority holds an `@`, or it was truncated mid `user:password` (it
/// contains a `:`) and an `@` follows.
///
/// The masker errs toward redaction. A span such as `host:5432` is ambiguous:
/// a hidden separator (`user:123/w@host`) and a credential-free URL whose path
/// merely contains an `@` (`host:5432/db@tag`) look alike, so both are masked,
/// as is everything before an `@` later in the path or query of a URL with
/// credentials. Those only lose log fidelity, never a secret. Only a bracketed
/// IPv6 host (`[::1]/db@tag`), whose `:` cannot belong to userinfo, also needs
/// a path delimiter after the `@`, as `@host/db` has.
fn userinfo_separator(rest: &str) -> Option<usize> {
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if !authority.contains(['@', ':']) {
        return None;
    }

    let at = rest.rfind('@')?;
    (authority.contains('@')
        || !authority.starts_with('[')
        || rest[at + 1..].contains(['/', '?', '#']))
    .then_some(at)
}

/// Byte ranges of the values of secret `name=value` pairs that follow a `?`
/// or `&` anywhere in `text`, found without first deciding where the query
/// starts. A value runs to the next `&` or `#`.
///
/// Text inside a raw password that looks like such a pair is reported too,
/// which only costs log fidelity.
fn secret_value_ranges(text: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut cursor = 0;
    while let Some(offset) = text[cursor..].find(['?', '&']) {
        let name_start = cursor + offset + 1;
        let end = text[name_start..]
            .find(['&', '#'])
            .map_or(text.len(), |offset| name_start + offset);
        cursor = name_start;
        if let Some(equals) = text[name_start..end].find('=') {
            let name = &text[name_start..name_start + equals];
            if is_secret_query_parameter(name) {
                ranges.push(name_start + equals + 1..end);
                cursor = end;
            }
        }
    }
    ranges
}

/// Replaces each of the ascending, disjoint `ranges` of `text` with `***`.
fn redact(text: &str, ranges: &[Range<usize>]) -> String {
    let mut redacted = String::with_capacity(text.len());
    let mut copied = 0;
    for range in ranges {
        redacted.push_str(&text[copied..range.start]);
        redacted.push_str("***");
        copied = range.end;
    }
    redacted.push_str(&text[copied..]);
    redacted
}

/// Masks secret query parameters in the portion of a URL after the host,
/// leaving the path and fragment untouched.
fn mask_query_in_tail(tail: &str) -> String {
    let (prefix, fragment) = tail
        .split_once('#')
        .map_or((tail, None), |(head, frag)| (head, Some(frag)));
    let (base, query) = prefix
        .split_once('?')
        .map_or((prefix, None), |(head, q)| (head, Some(q)));

    let mut masked = base.to_string();
    if let Some(query) = query {
        masked.push('?');
        masked.push_str(&mask_query_secrets(query));
    }
    if let Some(fragment) = fragment {
        masked.push('#');
        masked.push_str(fragment);
    }
    masked
}

pub(crate) fn sanitize_error_message(database_url: &str, message: &str) -> String {
    let sanitized = candidate_urls(database_url).into_iter().fold(
        message.to_string(),
        |sanitized, candidate| {
            let masked = mask_credentials(&candidate);
            if masked == candidate {
                sanitized
            } else {
                sanitized.replace(&candidate, &masked)
            }
        },
    );
    sanitize_message_database_urls(&sanitized, &candidate_schemes(database_url))
}

fn candidate_urls(database_url: &str) -> Vec<String> {
    let trimmed = database_url.trim();
    if trimmed.is_empty() {
        return vec![];
    }

    let mut candidates = vec![trimmed.to_string()];
    let lowered = lowercase_scheme(trimmed);
    push_candidate(&mut candidates, lowered.clone());
    add_scheme_aliases(&mut candidates, &lowered);
    candidates
}

fn candidate_schemes(database_url: &str) -> Vec<&'static str> {
    let trimmed = database_url.trim();
    if trimmed.is_empty() {
        return vec![];
    }

    let lowered = lowercase_scheme(trimmed);
    if lowered.starts_with("postgres://") || lowered.starts_with("postgresql://") {
        vec!["postgres://", "postgresql://"]
    } else if lowered.starts_with("mysql://") || lowered.starts_with("mariadb://") {
        vec!["mysql://", "mariadb://"]
    } else if lowered.starts_with("sqlite:") {
        vec!["sqlite:"]
    } else {
        vec![]
    }
}

fn push_candidate(candidates: &mut Vec<String>, candidate: String) {
    if !candidates.contains(&candidate) {
        candidates.push(candidate);
    }
}

fn add_scheme_aliases(candidates: &mut Vec<String>, url: &str) {
    if let Some(rest) = url.strip_prefix("mariadb://") {
        push_candidate(candidates, format!("mysql://{rest}"));
    } else if let Some(rest) = url.strip_prefix("mysql://") {
        push_candidate(candidates, format!("mariadb://{rest}"));
    }

    if let Some(rest) = url.strip_prefix("postgres://") {
        push_candidate(candidates, format!("postgresql://{rest}"));
    } else if let Some(rest) = url.strip_prefix("postgresql://") {
        push_candidate(candidates, format!("postgres://{rest}"));
    }
}

fn sanitize_message_database_urls(message: &str, schemes: &[&str]) -> String {
    if schemes.is_empty() {
        return message.to_string();
    }

    let mut sanitized = String::with_capacity(message.len());
    let mut cursor = 0;

    while cursor < message.len() {
        let Some((start, scheme)) = next_scheme_match(message, cursor, schemes) else {
            sanitized.push_str(&message[cursor..]);
            break;
        };

        sanitized.push_str(&message[cursor..start]);
        let end = url_token_end(message, start + scheme.len());
        let (url, trailing) = split_trailing_url_punctuation(&message[start..end]);
        sanitized.push_str(&mask_credentials(url));
        sanitized.push_str(trailing);
        cursor = end;
    }

    sanitized
}

fn next_scheme_match<'a>(
    message: &'a str,
    cursor: usize,
    schemes: &[&'a str],
) -> Option<(usize, &'a str)> {
    schemes
        .iter()
        .filter_map(|scheme| {
            message[cursor..]
                .find(scheme)
                .map(|offset| (cursor + offset, *scheme))
        })
        .min_by_key(|(offset, _scheme)| *offset)
}

fn url_token_end(message: &str, start: usize) -> usize {
    let tail = &message[start..];
    let offset = tail
        .find(|ch: char| ch.is_whitespace() || matches!(ch, '"' | '\'' | '<' | '>' | '`'))
        .unwrap_or(tail.len());
    start + offset
}

fn split_trailing_url_punctuation(token: &str) -> (&str, &str) {
    let trimmed_len = token
        .trim_end_matches([',', '.', ';', '!', '?', ')', ']', '}'])
        .len();
    token.split_at(trimmed_len)
}

fn mask_query_secrets(query: &str) -> String {
    query
        .split('&')
        .map(mask_query_parameter)
        .collect::<Vec<_>>()
        .join("&")
}

fn mask_query_parameter(parameter: &str) -> String {
    let Some((name, _value)) = parameter.split_once('=') else {
        return if is_secret_query_parameter(parameter) {
            format!("{parameter}=***")
        } else {
            parameter.to_string()
        };
    };

    if is_secret_query_parameter(name) {
        format!("{name}=***")
    } else {
        parameter.to_string()
    }
}

fn is_secret_query_parameter(name: &str) -> bool {
    let normalized = name.trim().to_ascii_lowercase();
    matches!(
        normalized.as_str(),
        "password"
            | "pass"
            | "pwd"
            | "token"
            | "access_token"
            | "auth_token"
            | "api_key"
            | "apikey"
            | "secret"
            | "sslkey"
    ) || normalized.ends_with("_password")
        || normalized.ends_with("_token")
        || normalized.ends_with("_secret")
        || normalized.ends_with("_key")
}

/// Lowercases only the URL scheme portion before the first `://`.
pub(crate) fn lowercase_scheme(url: &str) -> String {
    let t = url.trim();
    let Some(idx) = t.find("://") else {
        return t.to_string();
    };
    let (scheme, rest) = t.split_at(idx);
    format!("{}{}", scheme.to_ascii_lowercase(), rest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_credentials_and_preserves_path() {
        let masked = mask_credentials("postgres://user%40domain:pass@localhost/db");
        assert_eq!(masked, "postgres://***:***@localhost/db");
    }

    #[test]
    fn does_not_mask_urls_without_credentials() {
        let url = "postgres://localhost/db@v1";
        assert_eq!(mask_credentials(url), url);
    }

    #[test]
    fn does_not_mask_authority_with_at_sign_only_in_path() {
        // An `@` that appears in the path with nothing structured after it
        // carries no credentials, so an IPv6 host may not be mistaken for
        // userinfo.
        for url in ["postgres://[::1]/db@tag", "postgres://[::1]:5432/db@tag"] {
            assert_eq!(mask_credentials(url), url, "should not mask {url}");
        }
    }

    #[test]
    fn masks_ambiguous_authorities_toward_redaction() {
        // `host:5432/db@v1` reads the same as `user:123/w@host`, and an `@`
        // after a separator may belong to the password, so the userinfo runs
        // to the last `@`: losing log fidelity is safer than leaking a secret.
        for (url, masked) in [
            ("postgres://user:123/w@host", "postgres://***:***@host"),
            ("postgres://user:123?w@host", "postgres://***:***@host"),
            ("postgres://user:/w@host", "postgres://***:***@host"),
            ("postgres://localhost:5432/db@v1", "postgres://***:***@v1"),
            // A raw `@` in the password, before or after a raw separator.
            ("postgres://user:P/SS@WORD@host", "postgres://***:***@host"),
            (
                "postgres://user:P@SS/WORD@host/db",
                "postgres://***:***@host/db",
            ),
            // The last `@` may sit in a secret query value, which a raw
            // password can also look like: the whole value is hidden.
            (
                "postgres://user:pass@host/db?password=SECRET@SUFFIX&ssl",
                "postgres://***:***@***&ssl",
            ),
            (
                "postgres://USER:PASS?token=X@host/db",
                "postgres://***:***@***",
            ),
            (
                "postgres://user:pass@host/db?client@auth_token=SECRET",
                "postgres://***:***@auth_token=***",
            ),
            (
                "postgres://host/db?token=SECRET@SUFFIX",
                "postgres://host/db?token=***",
            ),
        ] {
            assert_eq!(mask_credentials(url), masked, "failed to mask {url}");
        }
    }

    #[test]
    fn masks_credentials_with_unencoded_password_separators() {
        // Raw `/`, `?`, and `#` inside a password truncate the naive authority
        // before the real `@`; the masker must still redact the credentials,
        // even when the password is numeric (and would parse as a port).
        for url in [
            "postgres://user:p/w@host/db",
            "postgres://user:p?w@host/db",
            "postgres://user:p#w@host/db",
            "postgres://user:123/w@host/db",
        ] {
            assert_eq!(
                mask_credentials(url),
                "postgres://***:***@host/db",
                "failed to mask {url}"
            );
        }
    }

    #[test]
    fn masks_credentials_with_unencoded_password_separators_and_no_path() {
        // A span such as `user:p` cannot be `host[:port]`, so the later `@`
        // ends the userinfo even when no path follows the host.
        for url in [
            "postgres://user:p/w@host",
            "postgres://user:p?w@host",
            "postgres://user:p#w@[::1]:5432",
        ] {
            assert_eq!(
                mask_credentials(url),
                url.replace(&url[11..url.find('@').unwrap()], "***:***"),
                "failed to mask {url}"
            );
        }
    }

    #[test]
    fn masks_credentials_for_bracketed_ipv6_hosts() {
        let masked = mask_credentials("postgres://user:pass@[::1]:5432/db");
        assert_eq!(masked, "postgres://***:***@[::1]:5432/db");
    }

    #[test]
    fn masks_credentials_when_password_separator_precedes_query() {
        // The query string is split only after the authority is located, so a
        // raw `?` in the password does not leak the credentials or the secret.
        let masked = mask_credentials("postgres://user:p?w@host/db?password=hunter2");
        assert_eq!(masked, "postgres://***:***@host/db?password=***");
    }

    #[test]
    fn masks_secret_query_parameters() {
        let masked = mask_credentials(
            "postgres://user:pass@localhost/db?password=hunter2&token=abc&sslmode=require",
        );
        assert_eq!(
            masked,
            "postgres://***:***@localhost/db?password=***&token=***&sslmode=require"
        );
    }

    #[test]
    fn sanitize_error_message_handles_mariadb_scheme_rewrites() {
        let message = "failed to connect to mysql://user:pass@localhost/db?token=abc";
        let sanitized =
            sanitize_error_message("mariadb://user:pass@localhost/db?token=abc", message);
        assert_eq!(
            sanitized,
            "failed to connect to mysql://***:***@localhost/db?token=***"
        );
    }

    #[test]
    fn sanitize_error_message_handles_postgres_scheme_rewrites() {
        let message = "failed to connect to postgresql://user:pass@localhost/db?password=hunter2";
        let sanitized = sanitize_error_message(
            "postgres://user:pass@localhost/db?password=hunter2",
            message,
        );
        assert_eq!(
            sanitized,
            "failed to connect to postgresql://***:***@localhost/db?password=***"
        );
    }

    #[test]
    fn sanitize_error_message_masks_query_secrets_after_upstream_credential_masking() {
        let message =
            "failed to connect to postgresql://***:***@localhost/db?sslmode=require&token=abc";
        let sanitized = sanitize_error_message(
            "postgres://user:pass@localhost/db?sslmode=require&token=abc",
            message,
        );
        assert_eq!(
            sanitized,
            "failed to connect to postgresql://***:***@localhost/db?sslmode=require&token=***"
        );
    }
}

#[cfg(test)]
mod properties {
    use super::*;
    use proptest::prelude::*;
    use proptest::sample::select;

    // Every byte of userinfo and every secret value is upper case, while the
    // scheme, host, path, and non-secret parameters are lower case, so any
    // upper-case letter left in masked output is a leaked secret.
    const SCHEMES: &[&str] = &["postgres", "postgresql", "mysql", "mariadb"];
    const HOSTS: &[&str] = &["localhost", "db.internal", "10.0.0.1", "[::1]"];
    const PORTS: &[&str] = &["", ":5432", ":3306"];
    const PATHS: &[&str] = &["", "/app", "/app/schema"];
    const SECRET_PARAMETERS: &[&str] = &[
        "password",
        "token",
        "sslkey",
        "db_password",
        "api_key",
        "client@auth_token",
        "x/db_password",
    ];
    const PLAIN_PARAMETERS: &[&str] = &["sslmode=require", "application_name=relune", "ssl"];
    const FRAGMENTS: &[&str] = &["", "#frag"];
    // Raw separators a careless user may leave unencoded in a password,
    // including text that reads as a secret query pair.
    const PASSWORD_SEPARATORS: &[&str] = &["", "/", "?", "#", ":", "@", "?token=", "&password="];

    #[derive(Debug, Clone)]
    struct GeneratedUrl {
        scheme: &'static str,
        user: String,
        password: String,
        host: &'static str,
        port: &'static str,
        path: &'static str,
        query: Vec<(String, Option<String>)>,
        fragment: &'static str,
    }

    impl GeneratedUrl {
        fn parameter((name, secret): &(String, Option<String>), mask: bool) -> String {
            match secret {
                Some(_) if mask => format!("{name}=***"),
                Some(value) => format!("{name}={value}"),
                None => name.clone(),
            }
        }

        fn query_string(&self, mask: bool) -> String {
            if self.query.is_empty() {
                return String::new();
            }
            let parameters: Vec<String> = self
                .query
                .iter()
                .map(|parameter| Self::parameter(parameter, mask))
                .collect();
            format!("?{}", parameters.join("&"))
        }

        fn tail(&self, mask: bool) -> String {
            format!(
                "{}{}{}{}{}",
                self.host,
                self.port,
                self.path,
                self.query_string(mask),
                self.fragment
            )
        }

        fn with_credentials(&self) -> String {
            format!(
                "{}://{}:{}@{}",
                self.scheme,
                self.user,
                self.password,
                self.tail(false)
            )
        }

        fn without_credentials(&self) -> String {
            format!("{}://{}", self.scheme, self.tail(false))
        }

        /// The exact masked form, unless the password holds text that reads
        /// as a secret query pair, whose extent depends on what follows.
        fn masked(&self) -> Option<String> {
            if self.password.contains('=') {
                return None;
            }
            // The userinfo then runs to the last `@` in the query, if any. Past
            // one in a secret name, only the value is hidden; one in a secret
            // value hides that value whole. The output resumes after either.
            let Some(last) = self.query.iter().rposition(|(name, secret)| {
                name.contains('@') || secret.as_ref().is_some_and(|value| value.contains('@'))
            }) else {
                return Some(format!("{}://***:***@{}", self.scheme, self.tail(true)));
            };
            let (name, secret) = &self.query[last];
            let resumed = if secret.as_ref().is_some_and(|value| value.contains('@')) {
                "***".to_string()
            } else {
                let after_at = &name[name.rfind('@').unwrap() + 1..];
                Self::parameter(&(after_at.to_string(), secret.clone()), true)
            };
            let after = self.query[last + 1..]
                .iter()
                .fold(resumed, |mut after, parameter| {
                    after.push('&');
                    after.push_str(&Self::parameter(parameter, true));
                    after
                });
            Some(format!(
                "{}://***:***@{after}{}",
                self.scheme, self.fragment
            ))
        }

        fn without_secrets(&self) -> Self {
            Self {
                query: self
                    .query
                    .iter()
                    .filter(|(_, secret)| secret.is_none())
                    .cloned()
                    .collect(),
                ..self.clone()
            }
        }
    }

    /// Passwords may start with digits, which read like a port, or with a
    /// separator; the exact-output assertion catches leaks of either.
    fn password() -> impl Strategy<Value = String> {
        (
            "[A-Z]{0,4}|[0-9]{1,4}",
            prop::collection::vec((select(PASSWORD_SEPARATORS), "[A-Z]{1,4}"), 0..3),
        )
            .prop_map(|(head, rest)| {
                rest.into_iter()
                    .fold(head, |mut password, (separator, part)| {
                        password.push_str(separator);
                        password.push_str(&part);
                        password
                    })
            })
    }

    fn query_parameter() -> impl Strategy<Value = (String, Option<String>)> {
        prop_oneof![
            (select(SECRET_PARAMETERS), "[A-Z]{1,3}([@/?:][A-Z]{1,3})?")
                .prop_map(|(name, value)| (name.to_string(), Some(value))),
            select(PLAIN_PARAMETERS).prop_map(|parameter| (parameter.to_string(), None)),
        ]
    }

    fn generated_url() -> impl Strategy<Value = GeneratedUrl> {
        (
            (select(SCHEMES), "[A-Z]{1,6}", password()),
            (select(HOSTS), select(PORTS), select(PATHS)),
            prop::collection::vec(query_parameter(), 0..3),
            select(FRAGMENTS),
        )
            .prop_map(
                |((scheme, user, password), (host, port, path), query, fragment)| GeneratedUrl {
                    scheme,
                    user,
                    password,
                    host,
                    port,
                    path,
                    query,
                    fragment,
                },
            )
    }

    fn assert_no_secret(output: &str) -> Result<(), TestCaseError> {
        prop_assert!(
            !output.chars().any(|ch| ch.is_ascii_uppercase()),
            "secret leaked into {output:?}"
        );
        Ok(())
    }

    fn alias(scheme: &str) -> &'static str {
        match scheme {
            "postgres" => "postgresql",
            "postgresql" => "postgres",
            "mysql" => "mariadb",
            _ => "mysql",
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(256))]

        #[test]
        fn masking_redacts_every_credential_and_secret(url in generated_url()) {
            let masked = mask_credentials(&url.with_credentials());
            assert_no_secret(&masked)?;
            prop_assert!(masked.starts_with(&format!("{}://***:***@", url.scheme)), "{masked}");
            if let Some(expected) = url.masked() {
                prop_assert_eq!(masked, expected);
            }
        }

        #[test]
        fn masking_is_idempotent(url in generated_url()) {
            let masked = mask_credentials(&url.with_credentials());
            prop_assert_eq!(mask_credentials(&masked), masked);
        }

        #[test]
        fn masking_keeps_urls_without_secrets_unchanged(url in generated_url()) {
            let plain = url.without_secrets().without_credentials();
            prop_assert_eq!(mask_credentials(&plain), plain);
        }

        #[test]
        fn sanitized_errors_never_echo_secrets(
            url in generated_url(),
            use_alias in any::<bool>(),
            template in select(&["connect to {}: refused", "({}).", "'{}'", "{}, retrying"][..]),
        ) {
            let configured = url.with_credentials();
            let echoed = if use_alias {
                GeneratedUrl { scheme: alias(url.scheme), ..url.clone() }.with_credentials()
            } else {
                configured.clone()
            };
            let message = template.replace("{}", &echoed);
            assert_no_secret(&sanitize_error_message(&configured, &message))?;
        }
    }
}
