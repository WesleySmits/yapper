//! Shared credential detection and redaction for cached thread metadata and
//! outbound LLM prompts.

const SECRET_PREFIXES: &[&str] = &[
    "sk-",
    "sk_",
    "pk_live_",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "github_pat_",
    "xoxb-",
    "xoxp-",
    "xoxa-",
    "npm_",
    "glpat-",
];

const SECRET_ASSIGNMENT_KEYS: &[&str] = &[
    "api_key",
    "apikey",
    "api-key",
    "x-api-key",
    "access_token",
    "refresh_token",
    "id_token",
    "auth_token",
    "session_token",
    "session-token",
    "token",
    "secret",
    "secret_key",
    "secret-key",
    "secret_access_key",
    "secret-access-key",
    "access_key_id",
    "access-key-id",
    "aws_secret_access_key",
    "aws-secret-access-key",
    "aws_access_key_id",
    "aws-access-key-id",
    "aws_session_token",
    "aws-session-token",
    "client_secret",
    "password",
    "passwd",
    "authorization",
    "private_key",
    "cookie",
    "set-cookie",
    "session",
    "session_id",
    "sessionid",
];

const SECRET_KEY_SUFFIXES: &[&str] = &[
    "_api_key",
    "-api-key",
    "_apikey",
    "_token",
    "-token",
    "_secret",
    "-secret",
    "_secret_key",
    "-secret-key",
    "_secret_access_key",
    "-secret-access-key",
    "_access_key_id",
    "-access-key-id",
    "_password",
    "-password",
    "_passwd",
    "-passwd",
    "_private_key",
    "-private-key",
];

fn clean_key(raw: &str) -> String {
    raw.trim_matches(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-'))
        .to_ascii_lowercase()
}

fn is_secret_key(raw: &str) -> bool {
    let key = clean_key(raw);
    if SECRET_ASSIGNMENT_KEYS.contains(&key.as_str()) {
        return true;
    }
    key.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        && SECRET_KEY_SUFFIXES
            .iter()
            .any(|suffix| key.len() > suffix.len() && key.ends_with(suffix))
}

fn is_auth_scheme(raw: &str) -> bool {
    matches!(clean_key(raw).as_str(), "bearer" | "basic")
}

fn is_key_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
}

/// Detects both full JWTs (`eyJ... . ... . ...`) and truncated JWT prefixes
/// (`eyJ...` with enough base64url payload characters) so server-side truncation
/// cannot hide a JWT.
fn is_jwt_like(token: &str) -> bool {
    let trimmed =
        token.trim_matches(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '-' | '_' | '.'));
    if !trimmed.starts_with("eyJ") {
        return false;
    }
    let b64url = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    };
    let parts: Vec<&str> = trimmed.split('.').collect();
    match parts.as_slice() {
        [h, p, s] => {
            h.len() >= 10 && p.len() >= 10 && s.len() >= 8 && b64url(h) && b64url(p) && b64url(s)
        }
        // Truncated JWT cut before the second dot or inside the header/payload.
        [h, p] => h.len() >= 10 && p.len() >= 4 && b64url(h) && b64url(p),
        [h] => h.len() >= 16 && b64url(h),
        _ => false,
    }
}

fn is_aws_access_key_id(segment: &str) -> bool {
    segment.len() == 20
        && (segment.starts_with("AKIA") || segment.starts_with("ASIA"))
        && segment
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

fn is_google_api_key(segment: &str) -> bool {
    segment.len() >= 20 && segment.starts_with("AIza")
}

fn has_non_aws_secret_prefix(word: &str) -> bool {
    if word
        .split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-'))
        .any(is_google_api_key)
    {
        return true;
    }
    let lower = word.to_ascii_lowercase();
    lower
        .split(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-'))
        .any(|segment| {
            SECRET_PREFIXES
                .iter()
                .any(|prefix| segment.starts_with(prefix))
        })
}

fn has_secret_prefix(word: &str) -> bool {
    word.split(|c: char| !c.is_ascii_alphanumeric())
        .any(is_aws_access_key_id)
        || has_non_aws_secret_prefix(word)
}

/// Replaces only bounded 20-char uppercase AWS access key IDs (`AKIA`/`ASIA`)
/// inside `word`, preserving surrounding punctuation or suffixes such as
/// `-prod` and `_prod`.
fn redact_aws_keys_in_word(word: &str) -> String {
    let bytes = word.as_bytes();
    let mut out = String::with_capacity(word.len());
    let mut i = 0;
    while i < bytes.len() {
        let at_boundary = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if at_boundary && (bytes[i..].starts_with(b"AKIA") || bytes[i..].starts_with(b"ASIA")) {
            let mut end = i;
            while end < bytes.len() && bytes[end].is_ascii_alphanumeric() {
                end += 1;
            }
            if is_aws_access_key_id(&word[i..end]) {
                out.push_str("[verborgen]");
                i = end;
                continue;
            }
        }
        let ch = word[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

#[derive(Clone, Copy)]
enum QuoteKind {
    Double,
    Single,
    Backtick(usize),
    EscapedDouble,
    EscapedSingle,
}

impl QuoteKind {
    fn open_at(bytes: &[u8], pos: usize) -> Option<(Self, usize)> {
        match (bytes.get(pos), bytes.get(pos + 1)) {
            (Some(b'\\'), Some(b'"')) => Some((Self::EscapedDouble, 2)),
            (Some(b'\\'), Some(b'\'')) => Some((Self::EscapedSingle, 2)),
            (Some(b'"'), _) => Some((Self::Double, 1)),
            (Some(b'\''), _) => Some((Self::Single, 1)),
            (Some(b'`'), _) => {
                let mut len = 0;
                while bytes.get(pos + len) == Some(&b'`') {
                    len += 1;
                }
                Some((Self::Backtick(len), len))
            }
            _ => None,
        }
    }

    fn matches_key_close(self, bytes: &[u8], pos: usize) -> Option<usize> {
        match self {
            Self::Double => (bytes.get(pos) == Some(&b'"')).then_some(1),
            Self::Single => (bytes.get(pos) == Some(&b'\'')).then_some(1),
            Self::Backtick(n) => {
                let mut len = 0;
                while bytes.get(pos + len) == Some(&b'`') {
                    len += 1;
                }
                (len == n).then_some(len)
            }
            Self::EscapedDouble => {
                (bytes.get(pos) == Some(&b'\\') && bytes.get(pos + 1) == Some(&b'"')).then_some(2)
            }
            Self::EscapedSingle => {
                (bytes.get(pos) == Some(&b'\\') && bytes.get(pos + 1) == Some(&b'\'')).then_some(2)
            }
        }
    }

    fn write_placeholder(self, out: &mut String) {
        match self {
            Self::Double => out.push_str("\"[verborgen]\""),
            Self::Single => out.push_str("'[verborgen]'"),
            Self::Backtick(n) => {
                for _ in 0..n {
                    out.push('`');
                }
                out.push_str("[verborgen]");
                for _ in 0..n {
                    out.push('`');
                }
            }
            Self::EscapedDouble => out.push_str("\\\"[verborgen]\\\""),
            Self::EscapedSingle => out.push_str("\\'[verborgen]\\'"),
        }
    }
}

/// Scans a value starting at byte index `start` in `text`.
/// - Quoted (`"..."`, `'...'`, `` `...` `` / `` ``...`` ``, `\"...\"`, `\'...\'`):
///   consumes through the matching closing delimiter (handling escaped quotes
///   and CommonMark backtick runs) or end of string if truncated.
/// - Unquoted: consumes up to the next whitespace or structural delimiter
///   (`,`, `;`, `}`, `]`, `)`, `&`).
fn scan_value_span(text: &str, start: usize) -> Option<(usize, Option<QuoteKind>)> {
    let bytes = text.as_bytes();
    if let Some((kind, open_len)) = QuoteKind::open_at(bytes, start) {
        let mut i = start + open_len;
        let inner_start = i;
        while i < bytes.len() {
            match kind {
                QuoteKind::Double | QuoteKind::Single => {
                    let quote_byte = if matches!(kind, QuoteKind::Double) {
                        b'"'
                    } else {
                        b'\''
                    };
                    if bytes[i] == quote_byte {
                        let inner = text[inner_start..i].trim();
                        return (!inner.is_empty()).then_some((i + 1, Some(kind)));
                    }
                    if bytes[i] == b'\\' && i + 1 < bytes.len() {
                        i += 2;
                        continue;
                    }
                    i += 1;
                }
                QuoteKind::Backtick(n) => {
                    if bytes[i] == b'`' {
                        let mut run = 0;
                        while bytes.get(i + run) == Some(&b'`') {
                            run += 1;
                        }
                        if run == n {
                            let inner = text[inner_start..i].trim();
                            return (!inner.is_empty()).then_some((i + run, Some(kind)));
                        }
                        i += run;
                        continue;
                    }
                    i += 1;
                }
                QuoteKind::EscapedDouble | QuoteKind::EscapedSingle => {
                    let quote_byte = if matches!(kind, QuoteKind::EscapedDouble) {
                        b'"'
                    } else {
                        b'\''
                    };
                    if bytes[i] == b'\\' {
                        let mut slashes = 0;
                        while bytes.get(i + slashes) == Some(&b'\\') {
                            slashes += 1;
                        }
                        if bytes.get(i + slashes) == Some(&quote_byte) && slashes % 2 == 1 {
                            // In escaped JSON, `\"` (1, 5, 9… backslashes -> even inner
                            // backslashes) closes the string, while `\\\"` (3, 7… backslashes
                            // -> odd inner backslashes) is an embedded literal quote.
                            if slashes % 4 == 1 {
                                let inner = text[inner_start..i + slashes - 1].trim();
                                return (!inner.is_empty())
                                    .then_some((i + slashes + 1, Some(kind)));
                            }
                            i += slashes + 1;
                            continue;
                        }
                        i += slashes;
                        continue;
                    }
                    i += 1;
                }
            }
        }
        // Truncated quoted value: redact everything through end of string.
        let inner = text[inner_start..].trim();
        return (!inner.is_empty()).then_some((bytes.len(), Some(kind)));
    }

    let mut i = start;
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() || matches!(b, b',' | b';' | b'}' | b']' | b')' | b'&') {
            break;
        }
        i += 1;
    }
    (i > start).then_some((i, None))
}

/// Consumes an entire HTTP Cookie header value (which contains semicolon-
/// separated `name=value` pairs) up to the next newline or closing quote.
fn scan_cookie_header_span(text: &str, start: usize) -> Option<(usize, Option<QuoteKind>)> {
    let bytes = text.as_bytes();
    if QuoteKind::open_at(bytes, start).is_some() {
        return scan_value_span(text, start);
    }
    let mut i = start;
    while i < bytes.len() && !matches!(bytes[i], b'\r' | b'\n') {
        i += 1;
    }
    let trimmed_end = text[start..i].trim_end().len() + start;
    (trimmed_end > start).then_some((trimmed_end, None))
}

/// Attempts to match a secret assignment starting at `pos` (where `pos` is a
/// valid key start boundary). Handles:
/// - `password: "my multi word secret"` / ``password: `multi word secret` ``
/// - `{"user":"a","password":"secret"}` (compact JSON)
/// - `{\"user\":\"a\",\"password\":\"secret\"}` (escaped JSON strings)
/// - `Cookie: theme=dark; session=xyz` (multi-pair Cookie headers)
/// - `api_key = opaque123` / `api_key=opaque123&other=1`
/// - `Authorization: Bearer opaque123`
///
/// Returns `(value_start, value_end, quote)` when matched.
fn match_assignment_at(text: &str, pos: usize) -> Option<(usize, usize, Option<QuoteKind>)> {
    let bytes = text.as_bytes();
    let mut i = pos;
    let key_quote = if let Some((kind, len)) = QuoteKind::open_at(bytes, i) {
        i += len;
        Some(kind)
    } else {
        None
    };

    let key_start = i;
    while i < bytes.len() && is_key_char(bytes[i]) {
        i += 1;
    }
    if i == key_start {
        return None;
    }
    let key = &text[key_start..i];
    if !is_secret_key(key) {
        return None;
    }
    if let Some(kind) = key_quote {
        let close_len = kind.matches_key_close(bytes, i)?;
        i += close_len;
    }

    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    let sep = *bytes.get(i)?;
    if !matches!(sep, b'=' | b':') {
        return None;
    }
    i += 1;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }

    let value_start = i;

    // `Cookie: a=1; session=xyz` / `Set-Cookie: sid=xyz; HttpOnly` -> redact
    // every pair through the end of the line.
    if sep == b':' && (key.eq_ignore_ascii_case("cookie") || key.eq_ignore_ascii_case("set-cookie"))
    {
        let (value_end, quote) = scan_cookie_header_span(text, value_start)?;
        return Some((value_start, value_end, quote));
    }

    // `Authorization: Bearer <token>` (unquoted two-word value).
    if key.eq_ignore_ascii_case("authorization")
        && QuoteKind::open_at(bytes, i).is_none()
        && let Some((scheme_end, None)) = scan_value_span(text, i)
        && is_auth_scheme(&text[i..scheme_end])
    {
        let mut next = scheme_end;
        while next < bytes.len() && bytes[next].is_ascii_whitespace() {
            next += 1;
        }
        if let Some((tok_end, quote)) = scan_value_span(text, next) {
            return Some((value_start, tok_end, quote));
        }
    }

    let (value_end, quote) = scan_value_span(text, value_start)?;
    Some((value_start, value_end, quote))
}

/// Attempts to match a standalone `Bearer <token>` or `Basic <token>` (quoted
/// or unquoted) starting at `pos`. Returns `(pos, value_end)`.
fn match_auth_scheme_at(text: &str, pos: usize) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut i = pos;
    while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
        i += 1;
    }
    if i == pos || !is_auth_scheme(&text[pos..i]) {
        return None;
    }
    let mut next = i;
    while next < bytes.len() && bytes[next].is_ascii_whitespace() {
        next += 1;
    }
    if next == i {
        return None;
    }
    let (tok_end, _) = scan_value_span(text, next)?;
    Some((pos, tok_end))
}

/// Redacts all structured assignments (`key=val`, `key: "multi word"`,
/// ``key: `multi word` ``, compact JSON, escaped JSON, Cookie headers, query
/// params) and `Bearer`/`Basic` values across `text`, returning
/// `(redacted_text, found_any)`.
fn redact_assignments_and_auth(text: &str) -> (String, bool) {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut found = false;
    let mut i = 0;

    while i < bytes.len() {
        let at_boundary = i == 0 || !is_key_char(bytes[i - 1]);
        if at_boundary {
            if let Some((val_start, val_end, quote)) = match_assignment_at(text, i) {
                out.push_str(&text[i..val_start]);
                match quote {
                    Some(kind) => kind.write_placeholder(&mut out),
                    None => out.push_str("[verborgen]"),
                }
                found = true;
                i = val_end;
                continue;
            }
            if let Some((_, val_end)) = match_auth_scheme_at(text, i) {
                out.push_str("[verborgen]");
                found = true;
                i = val_end;
                continue;
            }
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    (out, found)
}

/// Returns `true` when `text` appears to contain credentials, auth/cookie
/// headers, private key blocks, JWTs (full or truncated), compact or escaped
/// JSON secret fields, or attached/spaced/quoted/backticked secret assignments.
pub fn contains_credential(text: &str) -> bool {
    let upper = text.to_ascii_uppercase();
    if upper.contains("PRIVATE KEY") || upper.contains("-----BEGIN") {
        return true;
    }
    let (after_assignments, found_structured) = redact_assignments_and_auth(text);
    if found_structured {
        return true;
    }
    after_assignments
        .split_whitespace()
        .any(|word| has_secret_prefix(word) || is_jwt_like(word))
}

/// Returns `true` when a server-truncated excerpt ends on a dangling credential
/// marker (e.g. `Bearer`, `password:`, `api_key =`, `"password":`) whose value
/// was cut off at the truncation boundary.
pub fn ends_with_dangling_credential(text: &str) -> bool {
    let trimmed = text.trim_end();
    if trimmed.is_empty() {
        return false;
    }
    let stripped = trimmed.trim_end_matches(['=', ':', '"', '\'', '`', '\\', ' ', '\t']);
    if let Some(tail) = stripped
        .rsplit(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-'))
        .next()
        && (is_auth_scheme(tail) || is_secret_key(tail))
    {
        return true;
    }
    false
}

/// Redacts credential values and collapses whitespace/control characters so no
/// secret survives into cache files or outbound prompts.
pub fn redact_text(text: &str) -> String {
    let upper = text.to_ascii_uppercase();
    if upper.contains("PRIVATE KEY") || upper.contains("-----BEGIN") {
        return "[verborgen]".into();
    }
    let (after_assignments, _) = redact_assignments_and_auth(text);
    after_assignments
        .split_whitespace()
        .map(|word| {
            if has_non_aws_secret_prefix(word) || is_jwt_like(word) {
                "[verborgen]".to_owned()
            } else {
                redact_aws_keys_in_word(word)
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_and_redacts_spaced_attached_quoted_backticked_cookie_and_json_credentials() {
        for (sample, forbidden) in [
            ("password: opaquePassword123", "opaquePassword123"),
            ("password = opaquePassword123", "opaquePassword123"),
            ("password : opaquePassword123", "opaquePassword123"),
            ("password: \"multi second secret val\"", "multi"),
            ("password: \"multi second secret val\"", "second"),
            ("password: \"multi second secret val\"", "val"),
            ("password: `backtick multi tail88`", "backtick"),
            ("password: `backtick multi tail88`", "tail88"),
            ("password: ``double backtick ` innerTail66``", "double"),
            ("password: ``double backtick ` innerTail66``", "innerTail66"),
            ("token='another multi tail99'", "another"),
            ("token='another multi tail99'", "tail99"),
            (
                "Cookie: theme=dark; session=syntheticSession99",
                "syntheticSession99",
            ),
            ("Cookie: theme=dark; other=cookieVal77", "cookieVal77"),
            (
                r#"{"user":"alex","password":"jsonSecret999"}"#,
                "jsonSecret999",
            ),
            (
                r#"{\"user\":\"alex\",\"password\":\"escapedJsonSecret555\"}"#,
                "escapedJsonSecret555",
            ),
            (
                r#"{\"user\":\"alex\",\"password\":\"prefix\\\"embeddedSuffix444\"}"#,
                "embeddedSuffix444",
            ),
            (
                r#"{"a":1,"api_key":"jsonApiKey888","b":2}"#,
                "jsonApiKey888",
            ),
            (
                "https://x.test/?a=1&api_key=querySecret777&b=2",
                "querySecret777",
            ),
            (
                "AWS_SECRET_ACCESS_KEY=wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
                "wJalrXUtnFEMI",
            ),
            (
                "AWS_SESSION_TOKEN=syntheticSessionToken999",
                "syntheticSessionToken999",
            ),
            ("Bearer opaqueBearer000", "opaqueBearer000"),
            ("Authorization: Bearer opaqueAuth111", "opaqueAuth111"),
            (
                "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTYifQ.sig12345678",
                "eyJ",
            ),
            ("eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM", "eyJ"),
            ("-----BEGIN RSA PRIVATE KEY-----", "PRIVATE"),
        ] {
            assert!(contains_credential(sample), "missed: {sample}");
            let redacted = redact_text(sample);
            assert!(
                !redacted.contains(forbidden),
                "leaked {forbidden:?} in {sample:?} -> {redacted:?}"
            );
        }
    }

    #[test]
    fn ordinary_dutch_text_passes_cleanly() {
        for text in [
            "De tests voor PR 2 zijn groen en de index werkt snel.",
            "Asia Pacific expansion op https://example.test/_asia-pacific-news",
            "Gebruik task-prod en disk-cache zonder --set-notion-token",
        ] {
            assert!(!contains_credential(text), "false positive: {text}");
            assert!(!ends_with_dangling_credential(text));
            assert_eq!(redact_text(text), text);
        }
        for (sample, forbidden) in [
            ("ASIAIOSFODNN7EXAMPLE", "ASIAIOSFODNN7EXAMPLE"),
            ("AKIAIOSFODNN7EXAMPLE", "AKIAIOSFODNN7EXAMPLE"),
            ("AIzaSyD1234567890abcdef", "AIzaSyD1234567890abcdef"),
            (
                "[ASIAIOSFODNN7EXAMPLE](https://example.test)",
                "ASIAIOSFODNN7EXAMPLE",
            ),
            ("AKIAIOSFODNN7EXAMPLE,other", "AKIAIOSFODNN7EXAMPLE"),
            ("AKIAIOSFODNN7EXAMPLE-prod", "AKIAIOSFODNN7EXAMPLE"),
            ("AKIAIOSFODNN7EXAMPLE_prod", "AKIAIOSFODNN7EXAMPLE"),
            ("AKIAIOSFODNN7EXAMPLE-task-prod", "AKIAIOSFODNN7EXAMPLE"),
            (
                "[AIzaSyD1234567890abcdef](https://example.test)",
                "AIzaSyD1234567890abcdef",
            ),
        ] {
            assert!(contains_credential(sample), "missed: {sample}");
            assert!(!redact_text(sample).contains(forbidden), "leaked: {sample}");
        }
        assert_eq!(
            redact_text(
                "AKIAIOSFODNN7EXAMPLE-prod en AKIAIOSFODNN7EXAMPLE_prod en AKIAIOSFODNN7EXAMPLE-task-prod"
            ),
            "[verborgen]-prod en [verborgen]_prod en [verborgen]-task-prod"
        );
    }

    #[test]
    fn detects_dangling_credential_markers_at_truncation_edge() {
        assert!(ends_with_dangling_credential("Stuur header Bearer"));
        assert!(ends_with_dangling_credential("Config heeft password:"));
        assert!(ends_with_dangling_credential("Zet api_key ="));
        assert!(ends_with_dangling_credential(r#"{"user":"a","password":"#));
        assert!(ends_with_dangling_credential(r#"{\"password\":"#));
    }
}
