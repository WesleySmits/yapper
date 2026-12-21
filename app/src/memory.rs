//! Local, atomically cached memory page (`memory.md`) with optional read-only
//! background synchronization from the Notion page named in the local profile.
//!
//! Call startup reads exclusively from the in-memory [`MemoryCache`] (< 1 ms,
//! no disk or network I/O). Disk loading and optional Notion syncing happen on
//! background tasks so the first UI frame is never delayed.

use crate::profile::FocusAliases;
use serde_json::Value;
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use t3voice_core::logln;
use t3voice_core::redact::{contains_credential, ends_with_dangling_credential, redact_text};
use t3voice_core::secrets::{KEY_NOTION, SecretStore};
use tokio::sync::{Notify, mpsc};

/// Optional environment variable overriding the local `memory.md` path.
pub const MEMORY_PATH_ENV: &str = "T3VOICE_MEMORY_PATH";
/// Default path relative to `$HOME`.
pub const DEFAULT_RELATIVE_PATH: &str = ".local/share/t3-voice/memory.md";

/// Optional environment variable overriding the Notion page ID from the local
/// profile (`docs/profile.md`). Without either, Notion sync is off.
pub const NOTION_PAGE_ID_ENV: &str = "T3VOICE_NOTION_MEMORY_PAGE_ID";

/// Optional environment variable carrying a Notion integration token (fallback
/// when not stored in the macOS Keychain under `notion-token`).
pub const NOTION_TOKEN_ENV: &str = "T3VOICE_NOTION_TOKEN";
/// Optional environment variable overriding the Notion API base URL (for local
/// loopback mock tests; real tokens are only ever sent to `https://api.notion.com`).
pub const NOTION_API_BASE_ENV: &str = "T3VOICE_NOTION_API_BASE";
pub const DEFAULT_NOTION_API_BASE: &str = "https://api.notion.com";
pub const NOTION_VERSION: &str = "2022-06-28";
pub const MOCK_NOTION_TOKEN: &str = "mock-notion-token-not-a-secret";

/// Hard upper bound on `memory.md` length in Unicode scalar values.
pub const MAX_MEMORY_CHARS: usize = 2_000;
/// Bounded raw byte cap when reading `memory.md` from disk before parsing.
pub const MAX_MEMORY_FILE_BYTES: usize = MAX_MEMORY_CHARS * 4 + 4_096;
/// Conservative upper bound on estimated tokens for `memory.md`.
pub const MAX_MEMORY_TOKENS: usize = 650;
/// Maximum length of the single-line live focus summary for GPT-Live.
pub const LIVE_FOCUS_MAX_CHARS: usize = 200;
/// Periodic idle sync interval for optional Notion background refresh (30 min).
pub const PERIODIC_SYNC_INTERVAL: Duration = Duration::from_secs(30 * 60);

const NOTION_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_NOTION_PAGES: usize = 5;
const MAX_NOTION_RESPONSE_BYTES: usize = 512 * 1024;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

// ------------------------------------------------------------ calendar dates

/// Civil calendar date (`YYYY-MM-DD`) used for focus-period expiration checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct CalendarDate {
    pub year: i32,
    pub month: u8,
    pub day: u8,
}

impl CalendarDate {
    pub fn new(year: i32, month: u8, day: u8) -> Option<Self> {
        if !(1970..=9999).contains(&year) || !(1..=12).contains(&month) {
            return None;
        }
        let max_day = days_in_month(year, month);
        if day == 0 || day > max_day {
            return None;
        }
        Some(Self { year, month, day })
    }

    /// Current local calendar date (falling back to UTC if local time lookup fails).
    pub fn today() -> Self {
        #[cfg(target_os = "macos")]
        {
            if let Some(local) = local_date_macos() {
                return local;
            }
        }
        utc_date_from_unix_secs(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
        )
    }
}

#[cfg(target_os = "macos")]
fn local_date_macos() -> Option<CalendarDate> {
    let mut now: libc::time_t = 0;
    // SAFETY: `now` is a valid mutable pointer to `time_t`.
    let rc = unsafe { libc::time(&mut now) };
    if rc == -1 {
        return None;
    }
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: `now` and `tm` are valid pointers; `localtime_r` is thread-safe.
    let ptr = unsafe { libc::localtime_r(&now, &mut tm) };
    if ptr.is_null() {
        return None;
    }
    CalendarDate::new(tm.tm_year + 1900, (tm.tm_mon + 1) as u8, tm.tm_mday as u8)
}

fn utc_date_from_unix_secs(secs: u64) -> CalendarDate {
    // Howard Hinnant's civil-from-days algorithm (days since 1970-01-01).
    let z = (secs / 86_400) as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = (y + i64::from(m <= 2)) as i32;
    CalendarDate {
        year,
        month: m as u8,
        day: d as u8,
    }
}

fn days_in_month(year: i32, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FocusExpiry {
    /// No explicit date range on the Focus heading; remains active.
    Undated,
    /// Valid inclusive end date (`t/m YYYY-MM-DD`).
    ValidEnd(CalendarDate),
    /// Malformed or inverted date range (e.g. `2026-02-30` or `t/m ???`);
    /// treated as expired so stale goals never stay active indefinitely.
    Invalid,
}

impl FocusExpiry {
    fn is_expired(self, today: CalendarDate) -> bool {
        match self {
            Self::Undated => false,
            Self::ValidEnd(end) => end < today,
            Self::Invalid => true,
        }
    }
}

/// Scans `line` for numeric date-like tokens (`X-Y-Z` with ASCII digits).
/// Strict `YYYY-MM-DD` tokens that form a valid civil date are returned in
/// `valid`; any malformed or non-ISO numeric date token (e.g. `2026-2-3`,
/// `2026-02-30`, `17-12-2026`) sets `saw_invalid = true`.
fn scan_date_like_tokens(line: &str) -> (Vec<CalendarDate>, bool) {
    let bytes = line.as_bytes();
    let mut valid = Vec::new();
    let mut saw_invalid = false;
    let mut i = 0;

    while i < bytes.len() {
        let starts_digit =
            bytes[i].is_ascii_digit() && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric());
        if starts_digit {
            let mut end = i;
            while end < bytes.len() && (bytes[end].is_ascii_digit() || bytes[end] == b'-') {
                end += 1;
            }
            let seg = &line[i..end];
            let parts: Vec<&str> = seg.split('-').collect();
            if parts.len() >= 3 {
                if parts.len() == 3
                    && parts[0].len() == 4
                    && parts[1].len() == 2
                    && parts[2].len() == 2
                    && let (Ok(year), Ok(month), Ok(day)) = (
                        parts[0].parse::<i32>(),
                        parts[1].parse::<u8>(),
                        parts[2].parse::<u8>(),
                    )
                    && let Some(date) = CalendarDate::new(year, month, day)
                {
                    valid.push(date);
                } else {
                    saw_invalid = true;
                }
            } else if parts.len() == 2
                && parts[0].len() == 4
                && parts[0]
                    .parse::<i32>()
                    .is_ok_and(|y| (1970..=9999).contains(&y))
                && (!parts[1].is_empty() || bytes.get(end).is_none_or(|b| !b.is_ascii_alphabetic()))
            {
                saw_invalid = true;
            }
            i = end;
            continue;
        }
        i += 1;
    }

    (valid, saw_invalid)
}

fn find_last_expiry_marker(line: &str) -> Option<(usize, usize)> {
    let lower = line.to_ascii_lowercase();
    let mut best: Option<(usize, usize)> = None;
    for marker in ["tot en met", "t/m", "tot", "until"] {
        let mut search_from = 0;
        while let Some(rel) = lower[search_from..].find(marker) {
            let start = search_from + rel;
            let end = start + marker.len();
            let left_ok = lower[..start]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_alphanumeric());
            let right_ok = lower[end..]
                .chars()
                .next()
                .is_none_or(|c| !c.is_alphanumeric());
            if left_ok && right_ok && best.is_none_or(|(b_start, _)| start > b_start) {
                best = Some((start, end));
            }
            let step = lower[start..].chars().next().map_or(1, char::len_utf8);
            search_from = start + step;
        }
    }
    best
}

fn parse_focus_expiry(line: &str) -> FocusExpiry {
    let (valid, saw_invalid) = scan_date_like_tokens(line);
    if saw_invalid {
        return FocusExpiry::Invalid;
    }
    if let Some((marker_start, marker_end)) = find_last_expiry_marker(line) {
        let (before_dates, _) = scan_date_like_tokens(&line[..marker_start]);
        let (after_dates, _) = scan_date_like_tokens(&line[marker_end..]);
        let Some(&end) = after_dates.last() else {
            return FocusExpiry::Invalid;
        };
        if before_dates.first().is_some_and(|&start| start > end)
            || after_dates.first().is_some_and(|&start| start > end)
        {
            return FocusExpiry::Invalid;
        }
        return FocusExpiry::ValidEnd(end);
    }
    match valid.as_slice() {
        [] => FocusExpiry::Undated,
        [single] => FocusExpiry::ValidEnd(*single),
        [first, .., last] => {
            if first > last {
                FocusExpiry::Invalid
            } else {
                FocusExpiry::ValidEnd(*last)
            }
        }
    }
}

// ------------------------------------------------------ validation & parsing

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MemoryError {
    Empty,
    TooLong { chars: usize, max: usize },
    TooManyTokens { tokens: usize, max: usize },
    ContainsCredential,
    Io(String),
}

impl std::fmt::Display for MemoryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => write!(f, "geheugenbestand is leeg"),
            Self::TooLong { chars, max } => {
                write!(f, "geheugen is te groot ({chars} tekens, max {max})")
            }
            Self::TooManyTokens { tokens, max } => {
                write!(
                    f,
                    "geheugen overschrijdt tokenlimiet (~{tokens} tokens, max {max})"
                )
            }
            Self::ContainsCredential => {
                write!(
                    f,
                    "geheugen bevat nog een niet-gefilterde inloggegevensregel"
                )
            }
            Self::Io(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for MemoryError {}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FocusSection {
    /// Half-open line index range in [`MemoryDocument::lines`].
    line_start: usize,
    line_end: usize,
    /// Expiration status parsed from the Focus heading.
    expiry: FocusExpiry,
    /// Non-empty content lines directly under the Focus heading.
    body_lines: Vec<String>,
}

impl FocusSection {
    fn is_expired(&self, today: CalendarDate) -> bool {
        self.expiry.is_expired(today)
    }
}

/// Validated, sanitized in-memory representation of `memory.md`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemoryDocument {
    text: String,
    lines: Vec<String>,
    focus_sections: Vec<FocusSection>,
    redacted_credentials: bool,
}

impl MemoryDocument {
    /// Parses, sanitizes, and validates raw `memory.md` content.
    pub fn parse(raw: &str) -> std::result::Result<Self, MemoryError> {
        let normalized = normalize_text(raw);
        if normalized.is_empty() {
            return Err(MemoryError::Empty);
        }
        let raw_chars = normalized.chars().count();
        if raw_chars > MAX_MEMORY_CHARS {
            return Err(MemoryError::TooLong {
                chars: raw_chars,
                max: MAX_MEMORY_CHARS,
            });
        }

        let (sanitized, redacted_credentials) = sanitize_multiline(&normalized);
        let text = normalize_text(&sanitized);
        if text.is_empty() {
            return Err(MemoryError::Empty);
        }
        // Defense in depth across line boundaries: flattening whitespace must
        // reveal no residual credential or Notion token that slipped past
        // multiline sanitization.
        if has_residual_credential(&text) {
            return Err(MemoryError::ContainsCredential);
        }

        let chars = text.chars().count();
        if chars > MAX_MEMORY_CHARS {
            return Err(MemoryError::TooLong {
                chars,
                max: MAX_MEMORY_CHARS,
            });
        }
        let tokens = estimate_tokens(&text);
        if tokens > MAX_MEMORY_TOKENS {
            return Err(MemoryError::TooManyTokens {
                tokens,
                max: MAX_MEMORY_TOKENS,
            });
        }

        let lines: Vec<String> = text.lines().map(str::to_owned).collect();
        let focus_sections = parse_focus_sections(&lines);
        Ok(Self {
            text,
            lines,
            focus_sections,
            redacted_credentials,
        })
    }

    /// Canonical sanitized text as stored in `memory.md`.
    pub fn canonical_text(&self) -> &str {
        &self.text
    }

    /// True if credential redaction scrubbed at least one line during parsing.
    pub fn redacted_credentials(&self) -> bool {
        self.redacted_credentials
    }

    /// Memory text for the Sol backend prompt on `today`. Any expired or
    /// malformed-date Focus section is omitted so stale goals are never
    /// presented as active focus.
    pub fn backend_text_on(&self, today: CalendarDate) -> Option<String> {
        let has_expired = self
            .focus_sections
            .iter()
            .any(|section| section.is_expired(today));
        if !has_expired {
            return Some(self.text.clone());
        }
        let mut kept: Vec<&str> = Vec::with_capacity(self.lines.len());
        for (idx, line) in self.lines.iter().enumerate() {
            let excluded = self.focus_sections.iter().any(|section| {
                section.is_expired(today) && idx >= section.line_start && idx < section.line_end
            });
            if !excluded {
                kept.push(line.as_str());
            }
        }
        let rebuilt = normalize_text(&kept.join("\n"));
        (!rebuilt.is_empty()).then_some(rebuilt)
    }

    /// Ultra-short single-line current focus for GPT-Live (<= 200 chars), or
    /// `None` when no focus section is present or its end date is in the past.
    pub fn live_focus_line_on(&self, today: CalendarDate) -> Option<String> {
        let section = self
            .focus_sections
            .iter()
            .find(|section| !section.is_expired(today) && !section.body_lines.is_empty())?;
        let first = clean_focus_line(&section.body_lines[0]);
        if first.is_empty() {
            return None;
        }
        Some(truncate_chars(&first, LIVE_FOCUS_MAX_CHARS))
    }

    /// Deterministic list of focus project names/aliases derived from valid
    /// (non-expired) focus content for priority tier 4 of the thread index.
    pub fn focus_projects_on(&self, today: CalendarDate, aliases: &FocusAliases) -> Vec<String> {
        let combined = self
            .focus_sections
            .iter()
            .filter(|section| !section.is_expired(today))
            .flat_map(|section| section.body_lines.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join("\n");
        if combined.trim().is_empty() {
            return Vec::new();
        }
        derive_focus_projects(&combined, aliases)
    }
}

fn normalize_text(raw: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut prev_blank = true;
    for raw_line in raw.replace("\r\n", "\n").replace('\r', "\n").split('\n') {
        let cleaned: String = raw_line
            .chars()
            .filter_map(|ch| match ch {
                c if c.is_whitespace() => Some(' '),
                c if c.is_control() => None,
                c => Some(c),
            })
            .collect();
        let trimmed_end = cleaned.trim_end();
        if trimmed_end.trim().is_empty() {
            if !prev_blank {
                lines.push(String::new());
                prev_blank = true;
            }
        } else {
            lines.push(trimmed_end.to_owned());
            prev_blank = false;
        }
    }
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines.join("\n")
}

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')
}

/// Provider-prefixed standalone tokens with conservative minimum lengths so
/// tokens embedded in URL path/query segments or Markdown emphasis are caught
/// without false-positiving ordinary slugs.
const STANDALONE_TOKEN_PREFIXES: &[(&[u8], usize)] = &[
    (b"ntn_", 12),
    (b"secret_", 20),
    (b"github_pat_", 20),
    (b"pk_live_", 16),
    (b"glpat-", 16),
    (b"xoxb-", 16),
    (b"xoxp-", 16),
    (b"xoxa-", 16),
    (b"ghp_", 16),
    (b"gho_", 16),
    (b"ghu_", 16),
    (b"ghs_", 16),
    (b"npm_", 16),
    (b"sk-", 16),
    (b"sk_", 16),
];

fn matches_standalone_provider_token(core: &[u8]) -> bool {
    if STANDALONE_TOKEN_PREFIXES.iter().any(|(prefix, min_len)| {
        core.len() >= *min_len
            && core
                .get(..prefix.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    }) {
        return true;
    }
    // AWS access key IDs: uppercase `AKIA` or `ASIA` + 16 uppercase alphanumerics (20 chars total).
    if core.len() == 20
        && (core.starts_with(b"AKIA") || core.starts_with(b"ASIA"))
        && core
            .iter()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    {
        return true;
    }
    // Google API keys: case-sensitive `AIza` prefix + token characters.
    core.len() >= 20 && core.starts_with(b"AIza")
}

/// Scans `text` for:
/// 1. Provider-prefixed tokens (Notion `ntn_`/`secret_`, GitHub `ghp_`/etc.,
///    OpenAI `sk-`, Slack `xox*`, uppercase 20-char AWS `AKIA`/`ASIA` key IDs,
///    Google `AIza` keys) at any non-alphanumeric, URL, or leading-underscore
///    emphasis boundary.
/// 2. Standalone JWTs (`eyJ...`) and underscore-emphasized credentials
///    recognized by `t3voice_core::redact`, preserving trailing sentence
///    punctuation (`.`) and leaving mid-identifier underscores untouched.
fn redact_notion_tokens_in_text(text: &str) -> (String, bool) {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut found = false;
    let mut i = 0;

    while i < bytes.len() {
        let mut prev = i;
        while prev > 0 && bytes[prev - 1] == b'_' {
            prev -= 1;
        }
        let had_leading_underscore = prev < i;
        let at_alnum_boundary = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if at_alnum_boundary && (bytes[i..].starts_with(b"AKIA") || bytes[i..].starts_with(b"ASIA"))
        {
            let mut aws_end = i;
            while aws_end < bytes.len() && bytes[aws_end].is_ascii_alphanumeric() {
                aws_end += 1;
            }
            if aws_end - i == 20
                && bytes[i..aws_end]
                    .iter()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            {
                out.push_str("[verborgen]");
                found = true;
                i = aws_end;
                continue;
            }
        }
        let at_boundary = prev == 0 || !bytes[prev - 1].is_ascii_alphanumeric();
        if at_boundary && is_token_char(bytes[i]) && bytes[i] != b'_' {
            let mut end = i;
            while end < bytes.len() && is_token_char(bytes[end]) {
                end += 1;
            }
            let mut core_end = end;
            while core_end > i && bytes[core_end - 1] == b'_' {
                core_end -= 1;
            }
            if matches_standalone_provider_token(&bytes[i..core_end]) {
                out.push_str("[verborgen]");
                found = true;
                i = core_end;
                continue;
            }
            if had_leading_underscore || bytes[i..].starts_with(b"eyJ") {
                let mut jwt_end = end;
                while jwt_end < bytes.len()
                    && (is_token_char(bytes[jwt_end]) || bytes[jwt_end] == b'.')
                {
                    jwt_end += 1;
                }
                let mut jwt_core_end = jwt_end;
                while jwt_core_end > i && matches!(bytes[jwt_core_end - 1], b'_' | b'.') {
                    jwt_core_end -= 1;
                }
                if jwt_core_end > i && contains_credential(&text[i..jwt_core_end]) {
                    out.push_str("[verborgen]");
                    found = true;
                    i = jwt_core_end;
                    continue;
                }
            }
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    (out, found)
}

/// Unwraps Markdown emphasis (`***`, `___`, `**`, `__`, `*`, `_`, including
/// nested combinations like `**_api_key:_**`), smart quotes (`“...”`, `‘...’`,
/// `„...”`, `«...»`), and emphasized ASCII-quoted labels (`"**password**"`)
/// around secret labels so `t3voice_core::redact` always sees a clean label.
fn unwrap_markdown_credential_labels(text: &str) -> String {
    let mut current = text.to_owned();
    for _ in 0..4 {
        let next = unwrap_credential_label_wrappers_once(&current);
        if next == current {
            break;
        }
        current = next;
    }
    current
}

fn unwrap_credential_label_wrappers_once(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;

    while i < bytes.len() {
        let ch = text[i..].chars().next().unwrap();

        // Smart-quoted secret label such as `“password”:`, `“**password**”:`
        if let Some((_, closers)) = curly_quote_spec(ch) {
            let inner_start = i + ch.len_utf8();
            if let Some((close_start, after_idx)) = find_curly_close(text, inner_start, closers) {
                let inner = &text[inner_start..close_start];
                let after_close = &text[after_idx..];
                if !inner.is_empty()
                    && !inner.contains('\n')
                    && let Some(core) = extract_wrapped_credential_label(inner, after_close)
                {
                    out.push_str(core);
                    i = after_idx;
                    continue;
                }
            }
        }

        // ASCII-quoted label containing Markdown emphasis (`"**password**":`)
        if matches!(ch, '"' | '\'') {
            let inner_start = i + 1;
            if let Some(rel_close) = text[inner_start..].find(ch) {
                let close_start = inner_start + rel_close;
                let after_idx = close_start + 1;
                let inner = &text[inner_start..close_start];
                if !inner.is_empty()
                    && !inner.contains('\n')
                    && inner.contains(['*', '_'])
                    && let Some(core) = extract_wrapped_credential_label(inner, &text[after_idx..])
                {
                    out.push_str(core);
                    i = after_idx;
                    continue;
                }
            }
        }

        let prev_is_word = i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        let delim: Option<&[u8]> = if bytes[i..].starts_with(b"***") {
            Some(b"***")
        } else if !prev_is_word && bytes[i..].starts_with(b"___") {
            Some(b"___")
        } else if bytes[i..].starts_with(b"**") {
            Some(b"**")
        } else if !prev_is_word && bytes[i..].starts_with(b"__") {
            Some(b"__")
        } else if bytes[i] == b'*' {
            Some(b"*")
        } else if !prev_is_word && bytes[i] == b'_' {
            Some(b"_")
        } else {
            None
        };

        if let Some(d) = delim {
            let d_str = std::str::from_utf8(d).unwrap();
            let is_underscore = d[0] == b'_';
            let inner_start = i + d.len();
            if inner_start < bytes.len() && !bytes[inner_start].is_ascii_whitespace() {
                let mut search_from = inner_start;
                let mut matched_unwrapped: Option<(&str, usize)> = None;
                while let Some(rel_close) = text[search_from..].find(d_str) {
                    let close_start = search_from + rel_close;
                    let after_idx = close_start + d.len();
                    let inner = &text[inner_start..close_start];
                    if inner.contains('\n') {
                        break;
                    }
                    let right_flanking_ok = !is_underscore
                        || bytes
                            .get(after_idx)
                            .is_none_or(|b| !b.is_ascii_alphanumeric() && *b != b'_');
                    if right_flanking_ok
                        && !inner.is_empty()
                        && let Some(core) =
                            extract_wrapped_credential_label(inner, &text[after_idx..])
                    {
                        matched_unwrapped = Some((core, after_idx));
                        break;
                    }
                    search_from = after_idx;
                }
                if let Some((core, after_idx)) = matched_unwrapped {
                    out.push_str(core);
                    i = after_idx;
                    continue;
                }
                // Leading underscore emphasis opening a complete (possibly
                // multiline) assignment such as `__password: “first\ntail”__`,
                // `__"password": 'first\ntail'__`, or ``__`api_key`: 'first\ntail'__``:
                // `t3voice_core::redact` treats `_` as a key char, so strip the
                // leading emphasis underscores when immediately followed by a
                // bare, quoted, or backticked credential label + `:`/`=` (or
                // `Bearer `/`Basic `).
                if is_underscore {
                    let after_open = text[inner_start..].trim_start_matches(|c: char| {
                        matches!(
                            c,
                            '"' | '\''
                                | '\\'
                                | '`'
                                | '*'
                                | '_'
                                | '\u{201C}'
                                | '\u{201E}'
                                | '\u{2018}'
                                | '\u{00AB}'
                        )
                    });
                    let ident_len = after_open
                        .bytes()
                        .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                        .count();
                    let ident = &after_open[..ident_len];
                    let after_ident = after_open[ident_len..].trim_start_matches(|c: char| {
                        matches!(
                            c,
                            '"' | '\''
                                | '\\'
                                | '`'
                                | '*'
                                | '_'
                                | '\u{201D}'
                                | '\u{201C}'
                                | '\u{2019}'
                                | '\u{00BB}'
                        )
                    });
                    let followed_by_sep = after_ident.trim_start().starts_with([':', '=']);
                    let is_auth = (ident.eq_ignore_ascii_case("bearer")
                        || ident.eq_ignore_ascii_case("basic"))
                        && after_ident.starts_with(char::is_whitespace);
                    if !ident.is_empty()
                        && ends_with_dangling_credential(ident)
                        && (followed_by_sep || is_auth)
                    {
                        i = inner_start;
                        continue;
                    }
                }
            }
        }

        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn extract_wrapped_credential_label<'a>(inner: &'a str, after_close: &str) -> Option<&'a str> {
    let core = inner.trim_matches(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '*' | '_'
                    | '`'
                    | '"'
                    | '\''
                    | '\\'
                    | '\u{201C}'
                    | '\u{201D}'
                    | '\u{201E}'
                    | '\u{2018}'
                    | '\u{2019}'
                    | '\u{00AB}'
                    | '\u{00BB}'
            )
    });
    if core.is_empty() || !ends_with_dangling_credential(core) {
        return None;
    }
    let after_trimmed = after_close.trim_start_matches(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '*' | '_' | '"' | '\'' | '\\' | '\u{201D}' | '\u{2019}' | '\u{00BB}'
            )
    });
    let is_label = core.ends_with([':', '='])
        || after_trimmed.starts_with([':', '='])
        || core.eq_ignore_ascii_case("bearer")
        || core.eq_ignore_ascii_case("basic");
    is_label.then_some(core)
}

/// Removes Markdown emphasis markers (`*` / `_`) sitting immediately between a
/// credential opener (`password: `, `Bearer `) and an opening quote (`"`, `'`,
/// `` ` ``, `“`, `‘`, `„`, `«`), so values like `password: **“first\ntail”**`
/// are recognized and fully redacted.
fn strip_emphasis_before_credential_quote(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;

    while i < bytes.len() {
        if matches!(bytes[i], b'*' | b'_') && i > 0 && preceded_by_credential_opener(&text[..i]) {
            let mut end = i;
            while end < bytes.len() && matches!(bytes[end], b'*' | b'_') {
                end += 1;
            }
            if let Some(next_ch) = text[end..].chars().next()
                && (matches!(next_ch, '"' | '\'' | '`')
                    || curly_quote_spec(next_ch).is_some()
                    || (next_ch == '\\' && matches!(bytes.get(end + 1), Some(b'"' | b'\''))))
            {
                i = end;
                continue;
            }
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

/// Finds the matching closing curly quote starting from `inner_start`, ignoring
/// intra-word apostrophes (`first’s`) so multiline detection and normalization
/// share identical closing-boundary rules.
fn find_curly_close(text: &str, inner_start: usize, closers: &[char]) -> Option<(usize, usize)> {
    let mut j = inner_start;
    while j < text.len() {
        let c = text[j..].chars().next().unwrap();
        let c_len = c.len_utf8();
        if closers.contains(&c) {
            let is_inner_apostrophe = c == '\u{2019}'
                && text[..j]
                    .chars()
                    .next_back()
                    .is_some_and(char::is_alphanumeric)
                && text[j + c_len..]
                    .chars()
                    .next()
                    .is_some_and(char::is_alphanumeric);
            if !is_inner_apostrophe {
                return Some((j, j + c_len));
            }
        }
        j += c_len;
    }
    None
}

/// Normalizes Unicode curly quotes (`“...”`, `‘...’`, `„...”`, `«...»`) that
/// open a credential value into ASCII `"` / `'` so `t3voice_core::redact`
/// redacts the full single-line or multiline value, while leaving curly quotes
/// in ordinary prose untouched.
fn normalize_credential_curly_quotes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut i = 0;

    while i < text.len() {
        let ch = text[i..].chars().next().unwrap();
        let step = ch.len_utf8();
        if let Some((ascii_quote, closers)) = curly_quote_spec(ch)
            && i > 0
            && preceded_by_credential_opener(&text[..i])
        {
            out.push(ascii_quote);
            let inner_start = i + step;
            let (inner_end, next_idx, closed) = match find_curly_close(text, inner_start, closers) {
                Some((close_start, after_idx)) => (close_start, after_idx, true),
                None => (text.len(), text.len(), false),
            };
            for c in text[inner_start..inner_end].chars() {
                if c == ascii_quote || c == '\\' {
                    out.push('\\');
                }
                out.push(c);
            }
            if closed {
                out.push(ascii_quote);
            }
            i = next_idx;
            continue;
        }
        out.push(ch);
        i += step;
    }

    out
}

fn curly_quote_spec(ch: char) -> Option<(char, &'static [char])> {
    match ch {
        '\u{201C}' => Some(('"', &['\u{201D}'])),
        '\u{201E}' => Some(('"', &['\u{201D}', '\u{201C}'])),
        '\u{2018}' => Some(('\'', &['\u{2019}'])),
        '\u{00AB}' => Some(('"', &['\u{00BB}'])),
        _ => None,
    }
}

/// Defense-in-depth check across line boundaries. Replaces bare `[verborgen]`
/// placeholders with quoted `"[verborgen]"` in a temporary flattened copy so
/// `redact_text` is strictly idempotent on already-redacted `key: [verborgen]`
/// pairs while still catching any unredacted or cross-line secret.
fn has_residual_credential(text: &str) -> bool {
    let unwrapped = normalize_credential_curly_quotes(&strip_emphasis_before_credential_quote(
        &unwrap_markdown_credential_labels(text),
    ));
    let flattened = unwrapped.split_whitespace().collect::<Vec<_>>().join(" ");
    let (_, residual_notion) = redact_notion_tokens_in_text(&flattened);
    if residual_notion {
        return true;
    }
    let check_copy = quote_bare_placeholders(&flattened);
    redact_text(&check_copy) != check_copy
}

fn quote_bare_placeholders(text: &str) -> String {
    const PLACEHOLDER: &str = "[verborgen]";
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        if text[i..].starts_with(PLACEHOLDER) {
            let prev_is_quote = i > 0 && matches!(bytes[i - 1], b'"' | b'\'' | b'`');
            let end = i + PLACEHOLDER.len();
            let next_is_quote = (end < bytes.len() && matches!(bytes[end], b'"' | b'\'' | b'`'))
                || (bytes.get(end) == Some(&b'\\')
                    && matches!(bytes.get(end + 1), Some(b'"' | b'\'')));
            if prev_is_quote && next_is_quote {
                out.push_str(PLACEHOLDER);
            } else {
                out.push('"');
                out.push_str(PLACEHOLDER);
                out.push('"');
            }
            i = end;
        } else {
            let ch = text[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Replaces bare `[verborgen]` immediately following an assignment separator
/// (`:` or `=`) with quoted `"[verborgen]"` so saved output is strictly
/// idempotent across save/reload cycles (`redact_text` treats `]` as an
/// unquoted delimiter, which would otherwise turn `key: [verborgen]` into
/// `key: [verborgen]]` on reload).
fn stabilize_redacted_placeholders(text: &str) -> String {
    const PLACEHOLDER: &str = "[verborgen]";
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;

    while i < bytes.len() {
        if text[i..].starts_with(PLACEHOLDER) {
            let prev_non_space = text[..i].trim_end_matches([' ', '\t']).as_bytes().last();
            if matches!(prev_non_space, Some(b':' | b'=')) {
                out.push('"');
                out.push_str(PLACEHOLDER);
                out.push('"');
                i += PLACEHOLDER.len();
                continue;
            }
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Phase A: strip complete PEM private-key / certificate-key blocks BEFORE any
/// dangling-label line joining so `private_key:\n-----BEGIN ...-----` never
/// leaves key body lines behind.
fn strip_pem_blocks(text: &str) -> (Vec<String>, bool) {
    let mut out_lines = Vec::new();
    let mut redacted_any = false;
    let mut in_pem_block = false;

    for line in text.lines() {
        let upper = line.to_ascii_uppercase();
        if upper.contains("-----BEGIN")
            && (upper.contains("PRIVATE KEY")
                || upper.contains("RSA")
                || upper.contains("EC ")
                || upper.contains("OPENSSH")
                || upper.contains("PGP"))
        {
            in_pem_block = !upper.contains("-----END");
            redacted_any = true;
            out_lines.push("[verborgen]".to_owned());
            continue;
        }
        if in_pem_block {
            redacted_any = true;
            if upper.contains("-----END") {
                in_pem_block = false;
            }
            continue;
        }
        out_lines.push(line.to_owned());
    }
    (out_lines, redacted_any)
}

/// True when `prefix` ends with either a secret assignment separator (`:`/`=`)
/// or a whitespace-terminated auth scheme (`Bearer ` / `Basic `), optionally
/// followed by Markdown emphasis markers (`*` / `_`) opening a formatted value,
/// ensuring ordinary possessives like `The token's expiration` are never
/// mistaken for credential value openers.
fn preceded_by_credential_opener(prefix: &str) -> bool {
    let without_emphasis = prefix.trim_end_matches(['*', '_']);
    let trimmed = without_emphasis.trim_end_matches([' ', '\t']);
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.ends_with([':', '=']) {
        return ends_with_dangling_credential(trimmed);
    }
    if without_emphasis.len() > trimmed.len() {
        let last_word = trimmed
            .rsplit(|c: char| !c.is_ascii_alphabetic())
            .next()
            .unwrap_or("");
        return last_word.eq_ignore_ascii_case("bearer") || last_word.eq_ignore_ascii_case("basic");
    }
    false
}

/// True when `line` ends with an explicit credential continuation point:
/// - a secret assignment separator (`password:`, `api_key =`, `Authorization:`)
/// - an auth scheme (`Bearer`, `Basic`)
/// - or a bare secret key (`password`) ONLY when `next_line` begins with `:`/`=`.
fn should_join_dangling_line(line: &str, next_line: &str) -> bool {
    let trimmed = line.trim_end_matches([' ', '\t']);
    if !ends_with_dangling_credential(trimmed) {
        return false;
    }
    if trimmed.ends_with([':', '=']) {
        return true;
    }
    let stripped = trimmed.trim_end_matches(['"', '\'', '`', '\\']);
    let last_word = stripped
        .rsplit(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-'))
        .next()
        .unwrap_or("");
    if last_word.eq_ignore_ascii_case("bearer") || last_word.eq_ignore_ascii_case("basic") {
        return true;
    }
    next_line.trim_start().starts_with([':', '='])
}

/// Returns `true` when `text` contains a credential value (preceded by a
/// secret assignment separator or auth-scheme boundary) whose opening quote
/// delimiter (`"`, `'`, `` `...` ``, `\"`, `\'`, or curly quotes `“`, `„`, `‘`,
/// `«`) is not closed before EOF.
fn has_unclosed_credential_quote(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        let ch = text[i..].chars().next().unwrap();
        if let Some((_, closers)) = curly_quote_spec(ch)
            && i > 0
            && preceded_by_credential_opener(&text[..i])
        {
            if let Some((_, after_close)) = find_curly_close(text, i + ch.len_utf8(), closers) {
                i = after_close;
                continue;
            }
            return true;
        }

        let open = match (bytes[i], bytes.get(i + 1)) {
            (b'\\', Some(b'"')) => Some((b'"', true, 0usize, 2usize)),
            (b'\\', Some(b'\'')) => Some((b'\'', true, 0usize, 2usize)),
            (b'"', _) => Some((b'"', false, 0usize, 1usize)),
            (b'\'', _) => Some((b'\'', false, 0usize, 1usize)),
            (b'`', _) => {
                let mut run = 0;
                while i + run < bytes.len() && bytes[i + run] == b'`' {
                    run += 1;
                }
                Some((b'`', false, run, run))
            }
            _ => None,
        };

        if let Some((quote, escaped, backticks, open_len)) = open
            && i > 0
            && preceded_by_credential_opener(&text[..i])
        {
            if let Some(after_close) =
                find_closing_quote(bytes, i + open_len, quote, escaped, backticks)
            {
                i = after_close;
                continue;
            }
            return true;
        }

        i += ch.len_utf8();
    }

    false
}

fn find_closing_quote(
    bytes: &[u8],
    mut i: usize,
    quote: u8,
    escaped: bool,
    backticks: usize,
) -> Option<usize> {
    if backticks > 0 {
        while i < bytes.len() {
            if bytes[i] == b'`' {
                let mut run = 0;
                while i + run < bytes.len() && bytes[i + run] == b'`' {
                    run += 1;
                }
                if run == backticks {
                    return Some(i + run);
                }
                i += run;
                continue;
            }
            i += 1;
        }
        return None;
    }

    if escaped {
        while i < bytes.len() {
            if bytes[i] == b'\\' {
                let mut slashes = 0;
                while i + slashes < bytes.len() && bytes[i + slashes] == b'\\' {
                    slashes += 1;
                }
                if bytes.get(i + slashes) == Some(&quote) && slashes % 2 == 1 {
                    if slashes % 4 == 1 {
                        return Some(i + slashes + 1);
                    }
                    i += slashes + 1;
                    continue;
                }
                i += slashes;
                continue;
            }
            i += 1;
        }
        return None;
    }

    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == quote {
            return Some(i + 1);
        }
        i += 1;
    }
    None
}

fn sanitize_span(raw: &str) -> String {
    let without_value_emphasis = strip_emphasis_before_credential_quote(raw);
    let curly_normalized = normalize_credential_curly_quotes(&without_value_emphasis);
    // Redact structured assignments first so standalone-token replacement never
    // inserts `]` mid-value and truncates an assignment scan.
    let step1 = redact_text(&curly_normalized);
    let (step2, _) = redact_notion_tokens_in_text(&step1);
    stabilize_redacted_placeholders(&step2)
}

fn sanitize_multiline(text: &str) -> (String, bool) {
    let (raw_lines, mut redacted_any) = strip_pem_blocks(text);
    let lines: Vec<String> = raw_lines
        .into_iter()
        .map(|line| unwrap_markdown_credential_labels(&line))
        .collect();
    let mut out_lines = Vec::new();
    let mut idx = 0;

    while idx < lines.len() {
        let line = lines[idx].as_str();
        if line.trim().is_empty() {
            out_lines.push(String::new());
            idx += 1;
            continue;
        }

        // Phase B1: join dangling credential labels (`password:`, `Bearer`,
        // `Authorization:`, `private_key:`) with subsequent non-empty,
        // non-heading lines (stopping before recognized section headings so
        // `password:\n\n## Focus ...` preserves the Focus boundary while
        // `password:\n\n'first\ntail'` still redacts the separated value).
        if ends_with_dangling_credential(line) {
            let mut combined = line.to_owned();
            let mut last_idx = idx;
            let mut joined_any = false;
            let mut extra_lines = 0usize;
            while extra_lines < 4 {
                let Some(next_idx) =
                    (last_idx + 1..lines.len()).find(|&j| !lines[j].trim().is_empty())
                else {
                    break;
                };
                let next_line = lines[next_idx].as_str();
                if is_known_section_heading(next_line) {
                    break;
                }
                if !should_join_dangling_line(&combined, next_line) {
                    break;
                }
                combined.push(' ');
                combined.push_str(next_line.trim());
                last_idx = next_idx;
                joined_any = true;
                extra_lines += 1;
            }
            while has_unclosed_credential_quote(&combined) && last_idx + 1 < lines.len() {
                last_idx += 1;
                combined.push('\n');
                combined.push_str(&lines[last_idx]);
                joined_any = true;
            }
            if joined_any {
                redacted_any = true;
                out_lines.push(sanitize_span(&combined));
                idx = last_idx + 1;
                continue;
            }
            // An empty dangling separator (e.g. `password:` followed by a
            // section heading or EOF) is capped with a placeholder so the
            // section boundary stays intact without tripping the residual check.
            let trimmed = line.trim_end();
            if trimmed.ends_with([':', '=']) {
                redacted_any = true;
                out_lines.push(format!("{trimmed} \"[verborgen]\""));
                idx += 1;
                continue;
            }
        }

        // Phase B2: credential assignment whose quoted value spans multiple lines
        // (e.g. `password: "first\nsecond"` or `Developers' notes: password: 'first\ntail'`).
        // Pull lines until the credential's opening quote closes.
        if has_unclosed_credential_quote(line) {
            let mut combined = line.to_owned();
            let mut last_idx = idx;
            while has_unclosed_credential_quote(&combined) && last_idx + 1 < lines.len() {
                last_idx += 1;
                combined.push('\n');
                combined.push_str(&lines[last_idx]);
            }
            redacted_any = true;
            out_lines.push(sanitize_span(&combined));
            idx = last_idx + 1;
            continue;
        }

        let has_core_secret = contains_credential(line);
        let (notion_checked, has_notion_secret) = redact_notion_tokens_in_text(line);

        if has_core_secret || has_notion_secret {
            redacted_any = true;
            let cleaned = if has_core_secret {
                sanitize_span(line)
            } else {
                stabilize_redacted_placeholders(&notion_checked)
            };
            out_lines.push(cleaned);
        } else {
            out_lines.push(line.to_owned());
        }
        idx += 1;
    }
    (out_lines.join("\n"), redacted_any)
}

/// Conservative token estimator: bounds both normal Dutch prose (~3.5-4
/// chars/token) and dense punctuation or long unbroken token blobs.
pub fn estimate_tokens(text: &str) -> usize {
    let char_floor = text.chars().count().div_ceil(4);
    let mut pieces = 0usize;
    let mut alnum_run = 0usize;
    let flush_alnum = |run: &mut usize, total: &mut usize| {
        if *run > 0 {
            *total += if *run <= 8 {
                1
            } else if *run <= 16 {
                (*run).div_ceil(4)
            } else {
                (*run).div_ceil(3)
            };
            *run = 0;
        }
    };
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            alnum_run += 1;
        } else {
            flush_alnum(&mut alnum_run, &mut pieces);
            if !ch.is_whitespace() {
                pieces += 1;
            }
        }
    }
    flush_alnum(&mut alnum_run, &mut pieces);
    char_floor.max(pieces)
}

fn strip_heading_decoration(line: &str) -> &str {
    let mut s = line.trim();
    if s.starts_with('#') {
        s = s.trim_start_matches('#').trim();
    }
    if let Some(inner) = s.strip_prefix("**").and_then(|v| v.strip_suffix("**")) {
        s = inner.trim();
    } else if let Some(inner) = s.strip_prefix("__").and_then(|v| v.strip_suffix("__")) {
        s = inner.trim();
    }
    s
}

fn markdown_heading_level(line: &str) -> Option<usize> {
    let trimmed = line.trim_start();
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if hashes > 0 && hashes <= 6 && trimmed[hashes..].starts_with(char::is_whitespace) {
        Some(hashes)
    } else {
        None
    }
}

fn is_known_plain_section_heading(line: &str) -> bool {
    let stripped = strip_heading_decoration(line).to_ascii_lowercase();
    matches!(stripped.as_str(), "werk" | "werkwijze" | "bronnen")
}

fn is_known_section_heading(line: &str) -> bool {
    markdown_heading_level(line).is_some()
        || is_focus_heading(line)
        || is_known_plain_section_heading(line)
}

fn is_focus_heading(line: &str) -> bool {
    let stripped = strip_heading_decoration(line);
    let lower = stripped.to_ascii_lowercase();
    if lower == "focus" {
        return true;
    }
    let Some(rest) = lower.strip_prefix("focus") else {
        return false;
    };
    let trimmed = rest.trim_start();
    if trimmed.starts_with('|') || trimmed.starts_with(':') {
        return true;
    }
    if rest.starts_with(char::is_whitespace) {
        let (valid, saw_invalid) = scan_date_like_tokens(stripped);
        return !valid.is_empty() || saw_invalid || find_last_expiry_marker(stripped).is_some();
    }
    false
}

fn inline_focus_after_colon(line: &str) -> Option<String> {
    let stripped = strip_heading_decoration(line);
    if !stripped
        .as_bytes()
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"focus"))
    {
        return None;
    }
    let after_focus = stripped[5..].trim_start();
    let after_colon = after_focus.strip_prefix(':')?.trim();
    (!after_colon.is_empty()).then(|| after_colon.to_owned())
}

fn parse_focus_sections(lines: &[String]) -> Vec<FocusSection> {
    let mut sections = Vec::new();
    let mut idx = 0;
    while idx < lines.len() {
        if !is_focus_heading(&lines[idx]) {
            idx += 1;
            continue;
        }
        let heading_idx = idx;
        let heading_level = markdown_heading_level(&lines[heading_idx]);
        let expiry = parse_focus_expiry(&lines[heading_idx]);
        let mut cursor = heading_idx + 1;
        let mut body_lines = Vec::new();

        if let Some(level) = heading_level {
            // Markdown Focus sections extend across blank lines and nested
            // subheadings until the next peer/higher Markdown heading (or known
            // plain section heading), so multi-paragraph expired goals never leak.
            while cursor < lines.len() {
                if let Some(next_level) = markdown_heading_level(&lines[cursor]) {
                    if next_level <= level {
                        break;
                    }
                } else if !lines[cursor].is_empty()
                    && (is_known_plain_section_heading(&lines[cursor])
                        || is_focus_heading(&lines[cursor]))
                {
                    break;
                }
                if !lines[cursor].is_empty() {
                    body_lines.push(lines[cursor].clone());
                }
                cursor += 1;
            }
        } else {
            // Plain-text Focus headings keep strict blank-line section
            // boundaries so an empty expired heading never absorbs the next section.
            while cursor < lines.len()
                && !lines[cursor].is_empty()
                && !is_known_section_heading(&lines[cursor])
            {
                body_lines.push(lines[cursor].clone());
                cursor += 1;
            }
        }

        if body_lines.is_empty()
            && let Some(inline) = inline_focus_after_colon(&lines[heading_idx])
        {
            body_lines.push(inline);
        }
        sections.push(FocusSection {
            line_start: heading_idx,
            line_end: cursor,
            expiry,
            body_lines,
        });
        idx = cursor;
    }
    sections
}

fn clean_focus_line(line: &str) -> String {
    let stripped = line
        .trim()
        .strip_prefix("- ")
        .or_else(|| line.trim().strip_prefix("* "))
        .or_else(|| line.trim().strip_prefix("• "))
        .unwrap_or(line.trim());
    stripped.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let prefix: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{}…", prefix.trim_end())
}

/// Derives a deterministic, deduplicated list of focus project names/aliases
/// from a valid focus text using the profile's alias groups (none without a
/// profile).
pub fn derive_focus_projects(focus_text: &str, aliases: &FocusAliases) -> Vec<String> {
    let lower = focus_text.to_lowercase();
    let mut result = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for group in aliases.groups() {
        if group
            .triggers
            .iter()
            .any(|trigger| contains_term_bounded(&lower, trigger))
        {
            for name in &group.names {
                if seen.insert(name.to_lowercase()) {
                    result.push(name.to_owned());
                }
            }
        }
    }
    result
}

/// Matches `needle` inside `haystack` (both already lowercased) on alphanumeric
/// boundaries so e.g. `QRT-retourflow` matches `qrt` and `tidewater-pilot`
/// matches `tidewater`, without matching inside unrelated words.
fn contains_term_bounded(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let needle_starts_alnum = needle.chars().next().is_some_and(char::is_alphanumeric);
    let needle_ends_alnum = needle.chars().last().is_some_and(char::is_alphanumeric);

    let mut search_from = 0;
    while let Some(rel) = haystack[search_from..].find(needle) {
        let start = search_from + rel;
        let end = start + needle.len();

        let left_ok = !needle_starts_alnum
            || haystack[..start]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_alphanumeric());
        let right_ok = !needle_ends_alnum
            || haystack[end..]
                .chars()
                .next()
                .is_none_or(|c| !c.is_alphanumeric());

        if left_ok && right_ok {
            return true;
        }
        let step = haystack[start..].chars().next().map_or(1, char::len_utf8);
        search_from = start + step;
    }
    false
}

// ------------------------------------------------------ memory cache & disk

/// Thread-safe in-memory cache backed by an atomically written `memory.md`.
/// Reads (`backend_text`, `live_focus_line`, `focus_projects`) touch only
/// `current` in RAM and never acquire `disk_io_lock` or hit disk/network.
pub struct MemoryCache {
    path: Option<PathBuf>,
    /// Alias groups from the local profile; empty without one.
    focus_aliases: FocusAliases,
    current: RwLock<Option<MemoryDocument>>,
    /// Serializes background disk loads and atomic saves so a slower reload
    /// can never publish a stale file over a newer Notion sync.
    disk_io_lock: Mutex<()>,
}

impl MemoryCache {
    pub fn new(path: Option<PathBuf>) -> Self {
        Self {
            path,
            focus_aliases: FocusAliases::default(),
            current: RwLock::new(None),
            disk_io_lock: Mutex::new(()),
        }
    }

    /// Resolves `T3VOICE_MEMORY_PATH`, falling back to
    /// `~/.local/share/t3-voice/memory.md`, with the profile's alias groups.
    pub fn from_env(focus_aliases: FocusAliases) -> Self {
        Self::new(resolve_memory_path()).with_focus_aliases(focus_aliases)
    }

    /// Uses `focus_aliases` to derive focus projects from the Focus section.
    pub fn with_focus_aliases(mut self, focus_aliases: FocusAliases) -> Self {
        self.focus_aliases = focus_aliases;
        self
    }

    /// Loads `memory.md` from disk using a bounded read. Missing files are
    /// silent; invalid or oversized files log a warning and keep any previous
    /// valid version.
    pub fn load_from_disk(&self) -> bool {
        let Some(path) = self.path.as_deref() else {
            return false;
        };
        let _io_guard = self.disk_io_lock.lock().unwrap_or_else(|e| e.into_inner());
        let raw = match read_bounded_file(path) {
            Ok(Some(content)) => content,
            Ok(None) => return false,
            Err(error) => {
                logln!(
                    "memory: lezen van {} mislukt ({error}); behoud vorige versie",
                    path.display()
                );
                return false;
            }
        };
        match self.update_from_text(&raw) {
            Ok(changed) => {
                if changed {
                    logln!(
                        "memory: geladen uit {} ({} tekens)",
                        path.display(),
                        self.canonical_len()
                    );
                }
                true
            }
            Err(_) => false,
        }
    }

    /// Validates `raw` and updates the in-memory cache. On any validation error,
    /// preserves the previous valid version and logs a warning.
    pub fn update_from_text(&self, raw: &str) -> std::result::Result<bool, MemoryError> {
        let doc = match MemoryDocument::parse(raw) {
            Ok(doc) => doc,
            Err(error) => {
                logln!(
                    "memory: ongeldige geheugeninhoud genegeerd ({error}); behoud vorige versie"
                );
                return Err(error);
            }
        };
        if doc.redacted_credentials() {
            logln!("memory: mogelijke inloggegevens in memory.md zijn verborgen");
        }
        let mut guard = self.current.write().unwrap_or_else(|e| e.into_inner());
        let changed = guard
            .as_ref()
            .is_none_or(|prev| prev.canonical_text() != doc.canonical_text());
        *guard = Some(doc);
        Ok(changed)
    }

    /// Validates `raw`, atomically writes `memory.md` if changed (or missing on
    /// disk), and updates the in-memory cache. Never overwrites a valid cache
    /// with invalid/oversized data.
    pub fn save_and_update(&self, raw: &str) -> std::result::Result<bool, MemoryError> {
        let doc = match MemoryDocument::parse(raw) {
            Ok(doc) => doc,
            Err(error) => {
                logln!(
                    "memory: gesynchroniseerde geheugeninhoud afgewezen ({error}); behoud vorige versie"
                );
                return Err(error);
            }
        };
        if doc.redacted_credentials() {
            logln!("memory: mogelijke inloggegevens in gesynchroniseerd geheugen zijn verborgen");
        }
        let _io_guard = self.disk_io_lock.lock().unwrap_or_else(|e| e.into_inner());
        let changed_in_mem = {
            let guard = self.current.read().unwrap_or_else(|e| e.into_inner());
            guard
                .as_ref()
                .is_none_or(|prev| prev.canonical_text() != doc.canonical_text())
        };
        if let Some(path) = self.path.as_deref() {
            let disk_matches = read_bounded_file(path)
                .ok()
                .flatten()
                .as_deref()
                .map(str::trim_end)
                == Some(doc.canonical_text());
            if (changed_in_mem || !disk_matches)
                && let Err(error) = atomic_write(path, &format!("{}\n", doc.canonical_text()))
            {
                logln!("memory: opslaan van memory.md mislukt ({error}); behoud vorige versie");
                return Err(error);
            }
        }
        let mut guard = self.current.write().unwrap_or_else(|e| e.into_inner());
        *guard = Some(doc);
        Ok(changed_in_mem)
    }

    pub fn canonical_len(&self) -> usize {
        self.current
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map_or(0, |doc| doc.canonical_text().chars().count())
    }

    /// Full sanitized memory text for Sol, omitting any expired Focus section.
    pub fn backend_text(&self) -> Option<String> {
        self.backend_text_on(CalendarDate::today())
    }

    pub fn backend_text_on(&self, today: CalendarDate) -> Option<String> {
        self.current
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(|doc| doc.backend_text_on(today))
    }

    /// Single-line current focus for GPT-Live (max 200 chars), or `None` when
    /// missing or expired.
    #[cfg(test)]
    pub fn live_focus_line(&self) -> Option<String> {
        self.live_focus_line_on(CalendarDate::today())
    }

    #[cfg(test)]
    pub fn live_focus_line_on(&self, today: CalendarDate) -> Option<String> {
        self.current
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(|doc| doc.live_focus_line_on(today))
    }

    /// Deterministic focus project names/aliases for thread-index priority rule 4.
    pub fn focus_projects(&self) -> Vec<String> {
        self.focus_projects_on(CalendarDate::today())
    }

    pub fn focus_projects_on(&self, today: CalendarDate) -> Vec<String> {
        self.current
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|doc| doc.focus_projects_on(today, &self.focus_aliases))
            .unwrap_or_default()
    }

    /// Reads `(backend_text, live_focus_line, focus_projects)` from a single
    /// consistent `MemoryDocument` snapshot so call prompts, focus badges, and
    /// summarizer-context invalidation never disagree across a concurrent refresh.
    pub fn snapshot_for_call(&self) -> (Option<String>, Option<String>, Vec<String>) {
        let today = CalendarDate::today();
        let guard = self.current.read().unwrap_or_else(|e| e.into_inner());
        match guard.as_ref() {
            Some(doc) => (
                doc.backend_text_on(today),
                doc.live_focus_line_on(today),
                doc.focus_projects_on(today, &self.focus_aliases),
            ),
            None => (None, None, Vec::new()),
        }
    }
}

pub fn resolve_memory_path() -> Option<PathBuf> {
    if let Some(override_path) = std::env::var_os(MEMORY_PATH_ENV).filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(override_path));
    }
    let home = std::env::var_os("HOME").filter(|v| !v.is_empty())?;
    Some(PathBuf::from(home).join(DEFAULT_RELATIVE_PATH))
}

fn read_bounded_file(path: &Path) -> std::result::Result<Option<String>, MemoryError> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(MemoryError::Io(error.to_string())),
    };
    let mut buf = Vec::new();
    file.take((MAX_MEMORY_FILE_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|error| MemoryError::Io(error.to_string()))?;
    if buf.len() > MAX_MEMORY_FILE_BYTES {
        return Err(MemoryError::TooLong {
            chars: buf.len(),
            max: MAX_MEMORY_CHARS,
        });
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|_| MemoryError::Io("memory.md bevat ongeldige UTF-8".into()))
}

fn atomic_write(path: &Path, content: &str) -> std::result::Result<(), MemoryError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|error| MemoryError::Io(format!("geheugenmap maken mislukt: {error}")))?;
    }
    let tmp_path = temp_path_for(path);
    let write_result = (|| -> std::io::Result<()> {
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp_path)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();

    if let Err(error) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(MemoryError::Io(format!(
            "memory.md opslaan mislukt: {error}"
        )));
    }
    Ok(())
}

fn temp_path_for(path: &Path) -> PathBuf {
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("memory.md");
    path.with_file_name(format!(".{name}.tmp.{pid}.{seq}"))
}

// --------------------------------------------------- optional Notion sync

#[derive(Clone, Debug)]
pub struct NotionSyncSettings {
    /// Page to sync; `None` (no env override and no profile page) disables
    /// Notion sync entirely, before any token lookup.
    pub page_id: Option<String>,
    pub api_base: String,
    pub env_token: Option<String>,
}

impl NotionSyncSettings {
    /// Environment first, then the profile page; no built-in default page.
    pub fn from_env(profile_page_id: Option<&str>) -> Self {
        Self::from_sources(
            |name| {
                std::env::var(name)
                    .ok()
                    .map(|v| v.trim().to_owned())
                    .filter(|v| !v.is_empty())
            },
            profile_page_id,
        )
    }

    fn from_sources(var: impl Fn(&str) -> Option<String>, profile_page_id: Option<&str>) -> Self {
        Self {
            page_id: var(NOTION_PAGE_ID_ENV).or_else(|| profile_page_id.map(str::to_owned)),
            api_base: var(NOTION_API_BASE_ENV).unwrap_or_else(|| DEFAULT_NOTION_API_BASE.into()),
            env_token: var(NOTION_TOKEN_ENV),
        }
    }

    /// True only when `api_base` targets Notion's official HTTPS host.
    pub fn sends_real_token(&self) -> bool {
        is_notion_api_base(&self.api_base)
    }

    /// True when `api_base` points at a local loopback HTTP mock server.
    pub fn is_loopback_mock(&self) -> bool {
        is_loopback_http(&self.api_base)
    }

    /// Resolves the Notion bearer token while ensuring a real token (from env
    /// or Keychain) never leaves the host `https://api.notion.com`.
    pub async fn resolve_token(&self, secrets: Arc<dyn SecretStore>) -> Option<String> {
        if self.sends_real_token() {
            if let Some(token) = &self.env_token {
                return Some(token.clone());
            }
            return match tokio::task::spawn_blocking(move || secrets.get(KEY_NOTION)).await {
                Ok(Ok(Some(token))) if !token.trim().is_empty() => Some(token.trim().to_owned()),
                Ok(Ok(_)) => None,
                Ok(Err(error)) => {
                    logln!("memory: Notion-token niet gelezen uit Keychain ({error})");
                    None
                }
                Err(_) => None,
            };
        }
        if self.is_loopback_mock() {
            return Some(MOCK_NOTION_TOKEN.into());
        }
        // Never echo raw `api_base` here in case it contains embedded credentials.
        logln!("memory: Notion-sync overgeslagen voor niet-vertrouwde API-host");
        None
    }
}

pub fn is_notion_api_base(url: &str) -> bool {
    url.strip_prefix("https://")
        .map(|rest| rest.split(['/', '?', '#']).next().unwrap_or(""))
        .is_some_and(|authority| authority == "api.notion.com")
}

fn is_loopback_http(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains('@') {
        return false;
    }
    if let Some(after_bracket) = authority.strip_prefix("[::1]") {
        return after_bracket.is_empty()
            || after_bracket
                .strip_prefix(':')
                .is_some_and(|port| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()));
    }
    let (host, port) = match authority.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (authority, None),
    };
    let port_ok = port.is_none_or(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    port_ok && matches!(host, "127.0.0.1" | "localhost")
}

fn is_valid_notion_page_id(page_id: &str) -> bool {
    let len = page_id.len();
    (32..=36).contains(&len) && page_id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

#[derive(Debug, PartialEq, Eq)]
pub enum NotionFetchError {
    /// Expected offline / network-unreachable failure: stay silent on local `memory.md`.
    Offline,
    /// Deferred because a voice call became active before the request ran.
    Paused,
    /// Protocol, HTTP status, pagination, or size-limit failure.
    Other(String),
}

fn classify_reqwest_error(error: &reqwest::Error, context: &str) -> NotionFetchError {
    if error.is_connect() || error.is_timeout() || error.is_request() {
        NotionFetchError::Offline
    } else {
        NotionFetchError::Other(format!("{context}: {error}"))
    }
}

async fn wait_for_call_active(call_active: &AtomicBool, call_started: &Notify) {
    loop {
        let notified = call_started.notified();
        if call_active.load(Ordering::SeqCst) {
            return;
        }
        notified.await;
    }
}

/// Fetches a Notion page's child blocks read-only and renders them to Markdown,
/// aborting immediately if a voice call becomes active while waiting for
/// response headers, chunks, or subsequent pages.
async fn fetch_notion_memory_page(
    api_base: &str,
    page_id: &str,
    token: &str,
    call_signal: Option<(&AtomicBool, &Notify)>,
) -> std::result::Result<String, NotionFetchError> {
    if !is_valid_notion_page_id(page_id) {
        return Err(NotionFetchError::Other("ongeldige Notion pagina-ID".into()));
    }
    let client = reqwest::Client::builder()
        .timeout(NOTION_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| NotionFetchError::Other("HTTP-client voor Notion kon niet starten".into()))?;

    let base = api_base.trim_end_matches('/');
    let mut blocks: Vec<Value> = Vec::new();
    let mut cursor: Option<String> = None;
    let mut completed = false;

    for _ in 0..MAX_NOTION_PAGES {
        if call_signal.is_some_and(|(flag, _)| flag.load(Ordering::SeqCst)) {
            return Err(NotionFetchError::Paused);
        }
        let mut url = format!("{base}/v1/blocks/{page_id}/children?page_size=100");
        if let Some(next) = &cursor {
            url.push_str("&start_cursor=");
            url.push_str(&percent_encode_query(next));
        }
        let send_fut = client
            .get(&url)
            .header("Authorization", format!("Bearer {token}"))
            .header("Notion-Version", NOTION_VERSION)
            .send();
        let mut response = match call_signal {
            Some((flag, notify)) => tokio::select! {
                biased;
                () = wait_for_call_active(flag, notify) => return Err(NotionFetchError::Paused),
                result = send_fut => result.map_err(|error| classify_reqwest_error(&error, "Notion-verzoek mislukt"))?,
            },
            None => send_fut
                .await
                .map_err(|error| classify_reqwest_error(&error, "Notion-verzoek mislukt"))?,
        };

        let status = response.status();
        if !status.is_success() {
            return Err(NotionFetchError::Other(format!(
                "Notion gaf HTTP-status {}",
                status.as_u16()
            )));
        }
        if response
            .content_length()
            .is_some_and(|len| len > MAX_NOTION_RESPONSE_BYTES as u64)
        {
            return Err(NotionFetchError::Other(
                "Notion-antwoord overschrijdt maximale grootte".into(),
            ));
        }
        let mut body = Vec::new();
        loop {
            let chunk = match call_signal {
                Some((flag, notify)) => tokio::select! {
                    biased;
                    () = wait_for_call_active(flag, notify) => return Err(NotionFetchError::Paused),
                    result = response.chunk() => result.map_err(|error| classify_reqwest_error(&error, "Notion-antwoord lezen mislukt"))?,
                },
                None => response.chunk().await.map_err(|error| {
                    classify_reqwest_error(&error, "Notion-antwoord lezen mislukt")
                })?,
            };
            let Some(chunk) = chunk else {
                break;
            };
            if body.len().saturating_add(chunk.len()) > MAX_NOTION_RESPONSE_BYTES {
                return Err(NotionFetchError::Other(
                    "Notion-antwoord overschrijdt maximale grootte".into(),
                ));
            }
            body.extend_from_slice(&chunk);
        }

        let payload: Value = serde_json::from_slice(&body)
            .map_err(|error| NotionFetchError::Other(format!("ongeldige Notion JSON: {error}")))?;
        let Some(results) = payload.get("results").and_then(Value::as_array) else {
            return Err(NotionFetchError::Other(
                "Notion-antwoord mist het veld results".into(),
            ));
        };
        blocks.extend(results.iter().cloned());

        let Some(has_more) = payload.get("has_more").and_then(Value::as_bool) else {
            return Err(NotionFetchError::Other(
                "Notion-antwoord mist een geldig boolean-veld has_more".into(),
            ));
        };
        if !has_more {
            completed = true;
            break;
        }
        let Some(next_cursor) = payload
            .get("next_cursor")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return Err(NotionFetchError::Other(
                "Notion-paginering mist next_cursor terwijl has_more true is".into(),
            ));
        };
        cursor = Some(next_cursor.to_owned());
    }

    if !completed {
        return Err(NotionFetchError::Other(
            "Notion-pagina overschrijdt maximaal aantal blokpagina's".into(),
        ));
    }

    Ok(render_notion_blocks(&blocks))
}

fn percent_encode_query(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "%{byte:02X}");
        }
    }
    out
}

/// Renders a list of Notion block objects into clean Markdown, preserving
/// heading markers (`#`, `##`, `###`) so section boundaries remain unambiguous.
pub fn render_notion_blocks(blocks: &[Value]) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut numbered_idx: usize = 0;

    let push_section_break = |lines: &mut Vec<String>| {
        if !lines.is_empty() && !lines.last().is_some_and(String::is_empty) {
            lines.push(String::new());
        }
    };

    for block in blocks {
        let block_type = block.get("type").and_then(Value::as_str).unwrap_or("");
        if block_type != "numbered_list_item" {
            numbered_idx = 0;
        }
        let Some(data) = block.get(block_type) else {
            if block_type == "divider" {
                push_section_break(&mut lines);
            }
            continue;
        };

        match block_type {
            "heading_1" | "heading_2" | "heading_3" => {
                let text = render_rich_text(data.get("rich_text"));
                if !text.is_empty() {
                    let prefix = match block_type {
                        "heading_1" => "#",
                        "heading_2" => "##",
                        _ => "###",
                    };
                    push_section_break(&mut lines);
                    lines.push(format!("{prefix} {text}"));
                }
            }
            "paragraph" | "quote" | "callout" | "code" => {
                let text = render_rich_text(data.get("rich_text"));
                if text.is_empty() {
                    push_section_break(&mut lines);
                } else {
                    lines.push(text);
                }
            }
            "bulleted_list_item" => {
                let text = render_rich_text(data.get("rich_text"));
                if !text.is_empty() {
                    lines.push(format!("- {text}"));
                }
            }
            "numbered_list_item" => {
                let text = render_rich_text(data.get("rich_text"));
                if !text.is_empty() {
                    numbered_idx += 1;
                    lines.push(format!("{numbered_idx}. {text}"));
                }
            }
            "to_do" => {
                let text = render_rich_text(data.get("rich_text"));
                if !text.is_empty() {
                    let checked = data
                        .get("checked")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let mark = if checked { "[x]" } else { "[ ]" };
                    lines.push(format!("{mark} {text}"));
                }
            }
            "divider" => {
                push_section_break(&mut lines);
            }
            "bookmark" | "link_preview" => {
                let url = data
                    .get("url")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                let caption = render_rich_text(data.get("caption"));
                match (caption.is_empty(), url.is_empty()) {
                    (false, false) if !caption.contains(url) => {
                        lines.push(format!("{caption} {url}"));
                    }
                    (false, _) => lines.push(caption),
                    (true, false) => lines.push(url.to_owned()),
                    (true, true) => {}
                }
            }
            _ => {}
        }
    }

    normalize_text(&lines.join("\n"))
}

fn render_rich_text(value: Option<&Value>) -> String {
    let Some(items) = value.and_then(Value::as_array) else {
        return String::new();
    };
    let mut out = String::new();
    for item in items {
        let plain = item.get("plain_text").and_then(Value::as_str).unwrap_or("");
        let href = item
            .get("href")
            .and_then(Value::as_str)
            .filter(|url| url.starts_with("https://") || url.starts_with("http://"));

        out.push_str(plain);
        if let Some(url) = href
            && !plain.contains(url)
        {
            if !out.is_empty() && !out.ends_with(char::is_whitespace) {
                out.push(' ');
            }
            out.push_str(url);
        }
    }
    out.trim().to_owned()
}

struct DeferredMemorySync {
    cache: Arc<MemoryCache>,
    settings: NotionSyncSettings,
    secrets: Arc<dyn SecretStore>,
    reload_disk_first: bool,
    on_focus_changed: Option<mpsc::UnboundedSender<()>>,
}

#[derive(Default)]
struct MemorySyncState {
    running: bool,
    deferred: Option<DeferredMemorySync>,
}

fn merge_deferred(slot: &mut Option<DeferredMemorySync>, next: DeferredMemorySync) {
    let merged = match slot.take() {
        Some(prev) => DeferredMemorySync {
            cache: next.cache,
            settings: next.settings,
            secrets: next.secrets,
            reload_disk_first: prev.reload_disk_first || next.reload_disk_first,
            on_focus_changed: next.on_focus_changed.or(prev.on_focus_changed),
        },
        None => next,
    };
    *slot = Some(merged);
}

/// Single-flight background coordinator for disk reload + optional Notion sync.
/// Defers Notion network sync while `call_active` is `true` and resumes once
/// the call returns to `Idle`.
#[derive(Clone, Default)]
pub struct MemorySyncCoordinator {
    state: Arc<Mutex<MemorySyncState>>,
    call_active: Arc<AtomicBool>,
    call_started: Arc<Notify>,
}

struct RunningGuard(Arc<Mutex<MemorySyncState>>);

impl Drop for RunningGuard {
    fn drop(&mut self) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).running = false;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NotionSyncResult {
    Synced,
    Skipped,
    Paused,
}

impl MemorySyncCoordinator {
    /// Creates a coordinator sharing the engine's `call_active` flag and
    /// `call_started` notifier so Notion sync cancels immediately on call start
    /// and resumes once the call returns to `Idle`.
    pub fn with_call_signal(call_active: Arc<AtomicBool>, call_started: Arc<Notify>) -> Self {
        Self {
            call_active,
            call_started,
            ..Self::default()
        }
    }

    #[cfg(test)]
    pub fn with_call_active(call_active: Arc<AtomicBool>) -> Self {
        Self::with_call_signal(call_active, Arc::new(Notify::new()))
    }

    fn stash_deferred(&self, next: DeferredMemorySync) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        merge_deferred(&mut state.deferred, next);
    }

    #[cfg(test)]
    fn is_running(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).running
    }

    /// Resumes a deferred Notion sync once the call is `Idle`. Atomically
    /// checks `deferred` and claims `running` under one lock so neither a
    /// non-empty deferred request nor a concurrent `trigger` can be dropped.
    pub fn resume_if_paused(&self) -> bool {
        if self.call_active.load(Ordering::SeqCst) {
            return false;
        }
        let req = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.running || self.call_active.load(Ordering::SeqCst) {
                return false;
            }
            let Some(req) = state.deferred.take() else {
                return false;
            };
            state.running = true;
            req
        };
        self.spawn_worker(RunningGuard(self.state.clone()), req);
        true
    }

    /// Spawns a non-blocking background sync if one is not already running.
    /// Defers the sync until `Idle` when a call is active. Sends a signal on
    /// `on_focus_changed` when a Notion update changes `focus_projects()` or
    /// `backend_text()`, so the engine can re-sort the thread index.
    pub fn trigger(
        &self,
        cache: Arc<MemoryCache>,
        settings: NotionSyncSettings,
        secrets: Arc<dyn SecretStore>,
        reload_disk_first: bool,
        on_focus_changed: Option<mpsc::UnboundedSender<()>>,
    ) {
        let req = DeferredMemorySync {
            cache,
            settings,
            secrets,
            reload_disk_first,
            on_focus_changed,
        };
        let to_spawn = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if self.call_active.load(Ordering::SeqCst) {
                merge_deferred(&mut state.deferred, req);
                None
            } else if state.running {
                None
            } else {
                state.running = true;
                Some(req)
            }
        };
        if let Some(req) = to_spawn {
            self.spawn_worker(RunningGuard(self.state.clone()), req);
        } else if !self.call_active.load(Ordering::SeqCst) {
            let _ = self.resume_if_paused();
        }
    }

    fn spawn_worker(&self, guard: RunningGuard, req: DeferredMemorySync) {
        let coordinator = self.clone();
        let DeferredMemorySync {
            cache,
            settings,
            secrets,
            reload_disk_first,
            on_focus_changed,
        } = req;
        tokio::spawn(async move {
            {
                let _guard = guard;
                if reload_disk_first {
                    let disk_cache = cache.clone();
                    let _ = tokio::task::spawn_blocking(move || disk_cache.load_from_disk()).await;
                }
                let before_focus = cache.focus_projects();
                let before_backend = cache.backend_text();
                match sync_from_notion_once_pausable(
                    cache.clone(),
                    &settings,
                    secrets.clone(),
                    Some((
                        coordinator.call_active.as_ref(),
                        coordinator.call_started.as_ref(),
                    )),
                )
                .await
                {
                    NotionSyncResult::Synced => {
                        let after_focus = cache.focus_projects();
                        let after_backend = cache.backend_text();
                        if (after_focus != before_focus || after_backend != before_backend)
                            && let Some(tx) = on_focus_changed
                        {
                            let _ = tx.send(());
                        }
                    }
                    NotionSyncResult::Paused => {
                        coordinator.stash_deferred(DeferredMemorySync {
                            cache,
                            settings,
                            secrets,
                            reload_disk_first: false,
                            on_focus_changed,
                        });
                    }
                    NotionSyncResult::Skipped => {}
                }
            }
            // Always check for any deferred refresh that arrived while this
            // worker was running (including after Synced/Skipped once Idle).
            if !coordinator.call_active.load(Ordering::SeqCst) {
                let _ = coordinator.resume_if_paused();
            }
        });
    }
}

/// Runs one optional Notion sync pass, validating and atomically updating
/// `memory.md` only when a token is configured and the fetched content is valid.
#[cfg(test)]
pub async fn sync_from_notion_once(
    cache: Arc<MemoryCache>,
    settings: &NotionSyncSettings,
    secrets: Arc<dyn SecretStore>,
) -> bool {
    matches!(
        sync_from_notion_once_pausable(cache, settings, secrets, None).await,
        NotionSyncResult::Synced
    )
}

async fn sync_from_notion_once_pausable(
    cache: Arc<MemoryCache>,
    settings: &NotionSyncSettings,
    secrets: Arc<dyn SecretStore>,
    call_signal: Option<(&AtomicBool, &Notify)>,
) -> NotionSyncResult {
    if call_signal.is_some_and(|(flag, _)| flag.load(Ordering::SeqCst)) {
        return NotionSyncResult::Paused;
    }
    let Some(page_id) = settings.page_id.as_deref() else {
        return NotionSyncResult::Skipped;
    };
    let token_fut = settings.resolve_token(secrets);
    let token = match call_signal {
        Some((flag, notify)) => tokio::select! {
            biased;
            () = wait_for_call_active(flag, notify) => return NotionSyncResult::Paused,
            resolved = token_fut => resolved,
        },
        None => token_fut.await,
    };
    let Some(token) = token else {
        return NotionSyncResult::Skipped;
    };
    let rendered =
        match fetch_notion_memory_page(&settings.api_base, page_id, &token, call_signal).await {
            Ok(text) => text,
            Err(NotionFetchError::Paused) => return NotionSyncResult::Paused,
            Err(NotionFetchError::Offline) => return NotionSyncResult::Skipped,
            Err(NotionFetchError::Other(error)) => {
                logln!("memory: Notion-sync mislukt ({error}); blijf op lokale memory.md");
                return NotionSyncResult::Skipped;
            }
        };
    let save_cache = cache.clone();
    match tokio::task::spawn_blocking(move || save_cache.save_and_update(&rendered)).await {
        Ok(Ok(changed)) => {
            if changed {
                logln!(
                    "memory: bijgewerkt vanuit Notion ({} tekens)",
                    cache.canonical_len()
                );
            }
            NotionSyncResult::Synced
        }
        Ok(Err(_)) => NotionSyncResult::Skipped,
        Err(_) => {
            logln!("memory: opslaan van memory.md afgebroken; behoud vorige versie");
            NotionSyncResult::Skipped
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::AliasGroup;
    use t3voice_core::secrets::MemoryStore;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    const TEST_NOTION_PAGE_ID: &str = "0123456789abcdef0123456789abcdef";

    struct TestAliases {
        triggers: &'static [&'static str],
        names: &'static [&'static str],
    }

    /// Deterministic project alias groups used to feed thread-index priority rule 4
    /// from the valid Focus section of `memory.md`.
    const TEST_FOCUS_PROJECTS: &[TestAliases] = &[
        TestAliases {
            triggers: &["qrt", "juniper.example", "juniper", "sparrow", "atlas"],
            names: &[
                "QRT",
                "juniper.example",
                "Sparrow",
                "atlas",
                "atlas-lumen-nwd",
            ],
        },
        TestAliases {
            triggers: &["tidewater"],
            names: &["tidewater"],
        },
        TestAliases {
            triggers: &["bluebird northwind", "bluebird-northwind"],
            names: &["Bluebird Northwind", "bluebird-northwind"],
        },
        TestAliases {
            triggers: &[
                "big blue copperleaf!",
                "big blue copperleaf",
                "big-blue-copperleaf",
            ],
            names: &[
                "Big Blue Copperleaf!",
                "Big Blue Copperleaf",
                "big-blue-copperleaf",
            ],
        },
        TestAliases {
            triggers: &["willow copperleaf", "pinecrest-meridian-orchard"],
            names: &["Willow Copperleaf", "pinecrest-meridian-orchard"],
        },
        TestAliases {
            triggers: &["saffron"],
            names: &["saffron"],
        },
        TestAliases {
            triggers: &["t3 voice", "t3-voice"],
            names: &["T3 Voice", "t3-voice"],
        },
    ];

    fn test_aliases() -> FocusAliases {
        let owned = |terms: &[&str]| terms.iter().map(|t| (*t).to_owned()).collect();
        FocusAliases::new(
            TEST_FOCUS_PROJECTS
                .iter()
                .map(|g| AliasGroup {
                    triggers: owned(g.triggers),
                    names: owned(g.names),
                })
                .collect(),
        )
        .unwrap()
    }

    const EXAMPLE_OWNER_MEMORY: &str = "\
Alex Example | Nederlands | Europe/Amsterdam
Ik ben zelfstandig ontwerper. Spreek me aan met je. Geef eerst het antwoord, daarna kort het bewijs, de onzekerheid en zo nodig de volgende stap.

Werk
Big Blue Copperleaf! is mijn ontwerpstudio. QRT is juniper.example en hoort bij Sparrow. Tidewater helpt bakkerijen hun bestellingen te plannen. Met Bluebird Northwind verkoop ik prints van stadskaarten. Ik bouw ook aan mijn willow copperleaf, Saffron en T3 Voice.

Focus | Goals | 2026-12-17 t/m 2026-12-31
Q4: QRT-retourflow vereenvoudigen, vaste klantenbasis, tidewater-pilot en prijsbesluit, Bluebird Northwind live met eerste bestellingen.

Werkwijze
Houd het simpel en correct. Bij vragen alleen lezen. Vraag akkoord voor publicatie, betalingen of verwijderen.

Bronnen
Start hier https://app.notion.com/p/58ec3b601e73d2348ada6a0487f724c1
Kennisindex https://app.notion.com/p/7233b16bb9e6be1414d3da30f9f07caf
Controleer status bij de bron. Gepland is niet uitgevoerd.";

    fn temp_path(label: &str) -> PathBuf {
        std::env::temp_dir()
            .join(format!(
                "t3voice-memory-test-{}-{}-{label}",
                std::process::id(),
                TEST_SEQ.fetch_add(1, Ordering::Relaxed)
            ))
            .join("memory.md")
    }

    struct RefusingStore;

    impl SecretStore for RefusingStore {
        fn get(&self, _key: &str) -> t3voice_core::Result<Option<String>> {
            panic!("no token lookup without a configured Notion page");
        }
        fn set(&self, _key: &str, _value: &str) -> t3voice_core::Result<()> {
            panic!("unexpected secret write");
        }
        fn delete(&self, _key: &str) -> t3voice_core::Result<()> {
            panic!("unexpected secret delete");
        }
    }

    const EXAMPLE_FOCUS_MEMORY: &str = "\
Example Owner | English

Focus | Goals | 2026-12-01 t/m 2026-12-31
Ship the Acme shop checkout and pick a Harbor CRM pilot.";

    #[test]
    fn without_profile_aliases_focus_text_stays_but_no_projects_are_derived() {
        let day = CalendarDate::new(2026, 12, 17).unwrap();
        let doc = MemoryDocument::parse(EXAMPLE_FOCUS_MEMORY).unwrap();
        assert_eq!(
            doc.live_focus_line_on(day).as_deref(),
            Some("Ship the Acme shop checkout and pick a Harbor CRM pilot.")
        );
        assert!(
            doc.focus_projects_on(day, &FocusAliases::default())
                .is_empty()
        );

        let path = temp_path("no-profile");
        let cache = MemoryCache::new(Some(path.clone()));
        cache.save_and_update(EXAMPLE_FOCUS_MEMORY).unwrap();
        assert!(cache.focus_projects_on(day).is_empty());
        assert!(cache.backend_text_on(day).unwrap().contains("Acme shop"));
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn profile_aliases_drive_focus_projects_with_word_boundaries() {
        let day = CalendarDate::new(2026, 12, 17).unwrap();
        let aliases = FocusAliases::new(vec![
            AliasGroup {
                triggers: vec!["Acme Shop".into(), "acme".into()],
                names: vec!["Acme".into(), "Acme Shop".into()],
            },
            AliasGroup {
                triggers: vec!["harbor crm".into()],
                names: vec!["Harbor CRM".into(), "harbor-crm".into()],
            },
            AliasGroup {
                triggers: vec!["acm".into()],
                names: vec!["Never".into()],
            },
        ])
        .unwrap();
        let doc = MemoryDocument::parse(EXAMPLE_FOCUS_MEMORY).unwrap();
        assert_eq!(
            doc.focus_projects_on(day, &aliases),
            vec!["Acme", "Acme Shop", "Harbor CRM", "harbor-crm"]
        );
        let cache = MemoryCache::new(None).with_focus_aliases(aliases);
        cache.update_from_text(EXAMPLE_FOCUS_MEMORY).unwrap();
        assert_eq!(cache.focus_projects_on(day).len(), 4);
    }

    #[test]
    fn notion_page_comes_from_env_then_profile_and_is_off_without_either() {
        let env = |page: Option<&'static str>| {
            move |name: &str| {
                (name == NOTION_PAGE_ID_ENV)
                    .then(|| page.map(str::to_owned))
                    .flatten()
            }
        };
        let other_id = "fedcba9876543210fedcba9876543210";
        let both = NotionSyncSettings::from_sources(env(Some(other_id)), Some(TEST_NOTION_PAGE_ID));
        assert_eq!(both.page_id.as_deref(), Some(other_id));
        let profile_only = NotionSyncSettings::from_sources(env(None), Some(TEST_NOTION_PAGE_ID));
        assert_eq!(profile_only.page_id.as_deref(), Some(TEST_NOTION_PAGE_ID));
        let neither = NotionSyncSettings::from_sources(env(None), None);
        assert_eq!(neither.page_id, None);
        assert_eq!(neither.api_base, DEFAULT_NOTION_API_BASE);
        assert_eq!(neither.env_token, None);
    }

    #[tokio::test]
    async fn notion_sync_without_page_never_reads_a_token_or_touches_memory() {
        let path = temp_path("no-page");
        let cache = Arc::new(MemoryCache::new(Some(path.clone())));
        let settings = NotionSyncSettings {
            page_id: None,
            api_base: DEFAULT_NOTION_API_BASE.into(),
            env_token: Some("would-be-sent".into()),
        };
        assert!(!sync_from_notion_once(cache.clone(), &settings, Arc::new(RefusingStore)).await);
        assert_eq!(cache.backend_text(), None);
        assert!(!path.exists());
    }

    #[test]
    fn missing_file_is_silent_and_returns_empty_memory() {
        let path = temp_path("missing");
        let cache = MemoryCache::new(Some(path)).with_focus_aliases(test_aliases());
        assert!(!cache.load_from_disk());
        assert_eq!(cache.backend_text(), None);
        assert_eq!(cache.live_focus_line(), None);
        assert!(cache.focus_projects().is_empty());
    }

    #[test]
    fn parses_example_owner_memory_and_derives_focus_and_projects() {
        let doc = MemoryDocument::parse(EXAMPLE_OWNER_MEMORY).expect("valid example owner memory");
        assert!(!doc.redacted_credentials());
        assert!(doc.canonical_text().chars().count() < MAX_MEMORY_CHARS);
        assert!(estimate_tokens(doc.canonical_text()) < MAX_MEMORY_TOKENS);

        let active_day = CalendarDate::new(2026, 12, 17).unwrap();
        let last_day = CalendarDate::new(2026, 12, 31).unwrap();
        for day in [active_day, last_day] {
            assert_eq!(
                doc.live_focus_line_on(day).as_deref(),
                Some(
                    "Q4: QRT-retourflow vereenvoudigen, vaste klantenbasis, tidewater-pilot en prijsbesluit, Bluebird Northwind live met eerste bestellingen."
                )
            );
            let backend = doc.backend_text_on(day).unwrap();
            assert!(backend.contains("Focus | Goals | 2026-12-17 t/m 2026-12-31"));
            assert!(backend.contains("Q4: QRT-retourflow"));

            assert_eq!(
                doc.focus_projects_on(day, &test_aliases()),
                vec![
                    "QRT",
                    "juniper.example",
                    "Sparrow",
                    "atlas",
                    "atlas-lumen-nwd",
                    "tidewater",
                    "Bluebird Northwind",
                    "bluebird-northwind",
                ]
            );
        }
    }

    #[test]
    fn expired_focus_hides_live_line_focus_projects_and_focus_section() {
        let doc = MemoryDocument::parse(EXAMPLE_OWNER_MEMORY).expect("valid");
        let expired_day = CalendarDate::new(2027, 1, 1).unwrap();

        assert_eq!(doc.live_focus_line_on(expired_day), None);
        assert!(
            doc.focus_projects_on(expired_day, &test_aliases())
                .is_empty()
        );

        let backend = doc.backend_text_on(expired_day).unwrap();
        assert!(!backend.contains("Focus | Goals"));
        assert!(!backend.contains("QRT-retourflow"));
        assert!(backend.contains("Alex Example | Nederlands | Europe/Amsterdam"));
        assert!(backend.contains("Werk\nBig Blue Copperleaf!"));
        assert!(backend.contains("Werkwijze\nHoud het simpel"));
        assert!(backend.contains("Bronnen\nStart hier"));
    }

    #[test]
    fn unicode_text_never_panics_during_redaction_or_parsing() {
        let sample = "café één naïve België Sparrow — 100€\nAsia Pacific expansion\nBron https://example.test/asia en https://example.test/asia-pacific-news en https://example.test/_asia-pacific-news\n\nFocus | Goals | 2026-12-17 t/m 2026-12-31\ncafé Sparrow uitbreiden.";
        let doc = MemoryDocument::parse(sample).expect("valid UTF-8 Dutch text");
        assert!(!doc.redacted_credentials());
        assert!(doc.canonical_text().contains("Asia Pacific expansion"));
        assert!(doc.canonical_text().contains("https://example.test/asia"));
        assert!(
            doc.canonical_text()
                .contains("https://example.test/asia-pacific-news")
        );
        assert!(
            doc.canonical_text()
                .contains("https://example.test/_asia-pacific-news")
        );
        let day = CalendarDate::new(2026, 12, 17).unwrap();
        assert_eq!(
            doc.live_focus_line_on(day).as_deref(),
            Some("café Sparrow uitbreiden.")
        );
        assert!(
            doc.focus_projects_on(day, &test_aliases())
                .iter()
                .any(|p| p == "Sparrow")
        );
    }

    #[test]
    fn malformed_or_inverted_focus_dates_never_stay_active_indefinitely() {
        let day = CalendarDate::new(2026, 12, 17).unwrap();
        for bad_heading in [
            "Focus | 2026-2-3",
            "Focus | 2026-12",
            "Focus | 2026-12-",
            "Focus | 2026-12-17 t/m 2026-12",
            "Focus | 2026-12-17 t/m 2026-12-",
            "Focus | 2026--12-31",
            "Focus | 2026-12--31",
            "Focus | t/m 2026-02-30",
            "Focus | Goals | 2026-12-17 t/m morgen",
            "Focus | Goals | 2026-12-17 t/m 2026-12-3",
            "Focus | Goals | 2026-12-17 t/m 2026-13-01",
            "Focus | Goals | 2026-12-31 t/m 2026-12-17",
            "Focus | t/m binnenkort",
        ] {
            let text = format!(
                "Alex Example\n\n{bad_heading}\ntidewater-pilot afmaken.\n\nOverig\nBehoud dit."
            );
            let doc = MemoryDocument::parse(&text).unwrap();
            assert_eq!(doc.live_focus_line_on(day), None, "{bad_heading}");
            assert!(
                doc.focus_projects_on(day, &test_aliases()).is_empty(),
                "{bad_heading}"
            );
            let backend = doc.backend_text_on(day).unwrap();
            assert!(!backend.contains("tidewater-pilot"), "{bad_heading}");
            assert!(backend.contains("Overig\nBehoud dit."), "{bad_heading}");
        }
    }

    #[test]
    fn ordinary_possessive_or_prose_token_preserves_following_focus_section_boundary() {
        let expired_day = CalendarDate::new(2027, 1, 1).unwrap();
        for sample in [
            "Alex Example\nThe token's expiration is automatic.\n\nFocus | t/m 2026-12-31\nVerlopen doel.",
            "Alex Example\nIk gebruik een token\n\nFocus | t/m 2026-12-31\nVerlopen doel.",
            "Alex Example\npassword:\n\n## Focus | t/m 2026-12-31\nVerlopen doel.",
            "Alex Example\npassword:\n## Focus | t/m 2026-12-31\nVerlopen doel.",
        ] {
            let doc = MemoryDocument::parse(sample).expect("valid prose");
            assert_eq!(doc.live_focus_line_on(expired_day), None, "{sample}");
            let backend = doc.backend_text_on(expired_day).unwrap();
            assert!(!backend.contains("Verlopen doel"), "{backend}");
            assert!(backend.contains("Alex Example"), "{backend}");
        }
    }

    #[test]
    fn expired_multi_paragraph_markdown_focus_is_fully_omitted() {
        let day = CalendarDate::new(2027, 1, 1).unwrap();
        let md = "\
Alex Example

## Focus | t/m 2026-12-31
Eerste alinea verlopen doelen.

### Werk
Geneste subkop met verlopen tidewater-doel.

Tweede alinea verlopen doelen.

## Eigen Sectie
Deze blijft behouden.";
        let doc = MemoryDocument::parse(md).unwrap();
        assert_eq!(doc.live_focus_line_on(day), None);
        assert!(doc.focus_projects_on(day, &test_aliases()).is_empty());
        let backend = doc.backend_text_on(day).unwrap();
        assert!(!backend.contains("Eerste alinea"));
        assert!(!backend.contains("### Werk"));
        assert!(!backend.contains("Geneste subkop"));
        assert!(!backend.contains("Tweede alinea"));
        assert!(backend.contains("## Eigen Sectie\nDeze blijft behouden."));
    }

    #[test]
    fn empty_expired_focus_heading_never_absorbs_unrelated_next_section() {
        let day = CalendarDate::new(2027, 1, 1).unwrap();
        // Plain-text custom heading after an empty expired Focus heading
        let plain = "Alex Example\n\nFocus | t/m 2026-12-31\n\nProjecten\ntidewater is belangrijk.";
        let doc = MemoryDocument::parse(plain).unwrap();
        let backend = doc.backend_text_on(day).unwrap();
        assert!(!backend.contains("Focus | t/m 2026-12-31"));
        assert!(backend.contains("Projecten\ntidewater is belangrijk."));

        // Notion-rendered Markdown headings preserve heading boundaries for any custom title
        let rendered = render_notion_blocks(&[
            serde_json::json!({
                "type": "paragraph",
                "paragraph": { "rich_text": [{"plain_text": "Alex Example"}] }
            }),
            serde_json::json!({
                "type": "heading_2",
                "heading_2": { "rich_text": [{"plain_text": "Focus | t/m 2026-12-31"}] }
            }),
            serde_json::json!({
                "type": "heading_2",
                "heading_2": { "rich_text": [{"plain_text": "Eigen Sectie"}] }
            }),
            serde_json::json!({
                "type": "paragraph",
                "paragraph": { "rich_text": [{"plain_text": "Moet altijd zichtbaar blijven."}] }
            }),
        ]);
        let doc = MemoryDocument::parse(&rendered).unwrap();
        let backend = doc.backend_text_on(day).unwrap();
        assert!(!backend.contains("Focus | t/m 2026-12-31"));
        assert!(backend.contains("## Eigen Sectie\nMoet altijd zichtbaar blijven."));
    }

    #[test]
    fn focus_heading_variants_with_single_end_date_or_no_date_work() {
        let single_end = "\
Alex Example

## Focus | t/m 2026-12-20
saffron uitrollen en Big Blue Copperleaf! site afmaken.

Werkwijze
Simpel.";
        let doc = MemoryDocument::parse(single_end).unwrap();
        assert_eq!(
            doc.live_focus_line_on(CalendarDate::new(2026, 12, 20).unwrap())
                .as_deref(),
            Some("saffron uitrollen en Big Blue Copperleaf! site afmaken.")
        );
        assert_eq!(
            doc.focus_projects_on(CalendarDate::new(2026, 12, 20).unwrap(), &test_aliases()),
            vec![
                "Big Blue Copperleaf!",
                "Big Blue Copperleaf",
                "big-blue-copperleaf",
                "saffron"
            ]
        );
        assert_eq!(
            doc.live_focus_line_on(CalendarDate::new(2026, 12, 21).unwrap()),
            None
        );

        let undated = "\
Alex Example

Focus | Doorlopend
- Willow Copperleaf en T3 Voice verfijnen.";
        let doc = MemoryDocument::parse(undated).unwrap();
        let far_future = CalendarDate::new(2035, 6, 1).unwrap();
        assert_eq!(
            doc.live_focus_line_on(far_future).as_deref(),
            Some("Willow Copperleaf en T3 Voice verfijnen.")
        );
        assert_eq!(
            doc.focus_projects_on(far_future, &test_aliases()),
            vec![
                "Willow Copperleaf",
                "pinecrest-meridian-orchard",
                "T3 Voice",
                "t3-voice"
            ]
        );
    }

    #[test]
    fn live_focus_line_truncates_at_200_chars() {
        let long_line = "Focusregel ".repeat(30);
        let text = format!("Alex\n\nFocus | Goals\n{long_line}");
        let doc = MemoryDocument::parse(&text).unwrap();
        let line = doc
            .live_focus_line_on(CalendarDate::new(2026, 12, 17).unwrap())
            .unwrap();
        assert!(line.chars().count() <= LIVE_FOCUS_MAX_CHARS);
        assert!(line.ends_with('…'));
    }

    #[test]
    fn oversized_empty_or_token_dense_updates_preserve_previous_valid_version() {
        let path = temp_path("preserve-valid");
        let cache = MemoryCache::new(Some(path.clone())).with_focus_aliases(test_aliases());
        assert_eq!(cache.save_and_update(EXAMPLE_OWNER_MEMORY), Ok(true));
        let original = cache.backend_text_on(CalendarDate::new(2026, 12, 17).unwrap());

        // > 2,000 chars rejected
        let too_long = "a".repeat(MAX_MEMORY_CHARS + 1);
        assert!(matches!(
            cache.save_and_update(&too_long),
            Err(MemoryError::TooLong { .. })
        ));
        // Empty rejected
        assert!(matches!(
            cache.save_and_update("   \n\n  "),
            Err(MemoryError::Empty)
        ));
        // Token-dense spam (< 2,000 chars, > 650 tokens) rejected
        let token_spam = "! ".repeat(700);
        assert!(token_spam.chars().count() <= MAX_MEMORY_CHARS);
        assert!(matches!(
            cache.save_and_update(&token_spam),
            Err(MemoryError::TooManyTokens { .. })
        ));

        // Previous valid version remains intact in RAM and on disk.
        assert_eq!(
            cache.backend_text_on(CalendarDate::new(2026, 12, 17).unwrap()),
            original
        );
        let on_disk = fs::read_to_string(&path).unwrap();
        assert!(on_disk.contains("Alex Example | Nederlands | Europe/Amsterdam"));

        // Oversized local file (> MAX_MEMORY_FILE_BYTES) also preserves RAM cache.
        fs::write(&path, "z".repeat(MAX_MEMORY_FILE_BYTES + 1_024)).unwrap();
        assert!(!cache.load_from_disk());
        assert_eq!(
            cache.backend_text_on(CalendarDate::new(2026, 12, 17).unwrap()),
            original
        );

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn credentials_multiline_and_url_attached_tokens_are_redacted_in_disk_and_backend() {
        let dirty = "\
Alex Example | Nederlands
Werk
API sleutel sk-proj-supersecret1234567890
Link https://example.test/?notion_token=ntn_1234567890abcdef&x=1
Koppeling notion_token=secret_1234567890abcdefghij
password:
multilineSecret987
password: \"superGeheim42\"
-----BEGIN RSA PRIVATE KEY-----
MIIEowIBAAKCAQEAnFakeKeyBodyLine1
MIIEowIBAAKCAQEAnFakeKeyBodyLine2
-----END RSA PRIVATE KEY-----

Werkwijze
Houd het simpel.";

        let path = temp_path("redacted-save");
        let cache = MemoryCache::new(Some(path.clone())).with_focus_aliases(test_aliases());
        assert_eq!(cache.save_and_update(dirty), Ok(true));

        let day = CalendarDate::new(2026, 12, 17).unwrap();
        let backend = cache.backend_text_on(day).unwrap();
        let saved = fs::read_to_string(&path).unwrap();

        for output in [backend.as_str(), saved.as_str()] {
            for secret in [
                "sk-proj-supersecret1234567890",
                "ntn_1234567890abcdef",
                "secret_1234567890abcdefghij",
                "multilineSecret987",
                "superGeheim42",
                "MIIEowIBAAKCAQEAnFakeKeyBodyLine1",
                "PRIVATE KEY",
            ] {
                assert!(!output.contains(secret), "leaked {secret} in:\n{output}");
            }
            assert!(output.contains("Alex Example | Nederlands"));
            assert!(output.contains("Werkwijze\nHoud het simpel."));
        }

        // Cross-line operator split (`password\n= secret`), multiline quoted
        // values, `private_key:` followed by a PEM block, and 3-/4-line
        // `Authorization` headers are redacted cleanly in both saved `memory.md`
        // and `backend_text_on(...)`, and remain byte-identical across reloads.
        for (idx, (sample, forbidden_parts)) in [
            ("Alex\npassword\n= splitSecret123", &["splitSecret123"][..]),
            (
                "Alex\npassword: \"firstLine\nsecondLineSecret555\"",
                &["firstLine", "secondLineSecret555"][..],
            ),
            (
                "Alex\nDevelopers' notes: password: 'first\nsynthetic-tail'",
                &["first", "synthetic-tail"][..],
            ),
            (
                "Alex\n**Password:** 'firstBold\nsynthetic-tail-bold'",
                &["firstBold", "synthetic-tail-bold"][..],
            ),
            (
                "Alex\n**Password**: 'firstBoldOutside\nsynthetic-tail-outside'",
                &["firstBoldOutside", "synthetic-tail-outside"][..],
            ),
            (
                "Alex\n_Password:_ 'firstUnder\nsynthetic-tail-under'",
                &["firstUnder", "synthetic-tail-under"][..],
            ),
            (
                "Alex\n_Password_: 'firstUnderOut\nsynthetic-tail-under-out'",
                &["firstUnderOut", "synthetic-tail-under-out"][..],
            ),
            (
                "Alex\n_api_key:_ 'firstApiKey\nsynthetic-tail-apikey'",
                &["firstApiKey", "synthetic-tail-apikey"][..],
            ),
            (
                "Alex\n**_api_key:_** 'firstNested\nsynthetic-tail-nested'",
                &["firstNested", "synthetic-tail-nested"][..],
            ),
            (
                "Alex\n\u{201C}password\u{201D}: \u{201C}firstSmartLabel\nsynthetic-tail-smart-label\u{201D}",
                &["firstSmartLabel", "synthetic-tail-smart-label"][..],
            ),
            (
                "Alex\n\u{201C}**password**\u{201D}: \u{201C}firstSmartEmph\nsynthetic-tail-smart-emph\u{201D}",
                &["firstSmartEmph", "synthetic-tail-smart-emph"][..],
            ),
            (
                "Alex\npassword: **\u{201C}firstBoldVal\nsynthetic-tail-bold-val\u{201D}**",
                &["firstBoldVal", "synthetic-tail-bold-val"][..],
            ),
            (
                "Alex\npassword: **'firstBoldAscii\nsynthetic-tail-bold-ascii'**",
                &["firstBoldAscii", "synthetic-tail-bold-ascii"][..],
            ),
            (
                "Alex\n__password: \u{201C}firstSynthetic\nsyntheticTail\u{201D}__",
                &["firstSynthetic", "syntheticTail"][..],
            ),
            (
                "Alex\n_api_key: 'firstUnderAssign\nsyntheticTailUnderAssign'_",
                &["firstUnderAssign", "syntheticTailUnderAssign"][..],
            ),
            (
                "Alex\n__\"password\": 'syntheticQuotedFirst\nsyntheticQuotedTail'__",
                &["syntheticQuotedFirst", "syntheticQuotedTail"][..],
            ),
            (
                "Alex\n__`api_key`: 'syntheticTickFirst\nsyntheticTickTail'__",
                &["syntheticTickFirst", "syntheticTickTail"][..],
            ),
            (
                "Alex\n__\u{201C}password\u{201D}: \u{201C}syntheticSmartFirst\nsyntheticSmartTail\u{201D}__",
                &["syntheticSmartFirst", "syntheticSmartTail"][..],
            ),
            (
                "Alex\n__\\\"password\\\": \\\"syntheticEscFirst\nsyntheticEscTail\\\"__",
                &["syntheticEscFirst", "syntheticEscTail"][..],
            ),
            (
                "Alex\n__\\\"password\\\"__: \\\"syntheticEscEmphFirst\nsyntheticEscEmphTail\\\"",
                &["syntheticEscEmphFirst", "syntheticEscEmphTail"][..],
            ),
            (
                "Alex\n_ntn_1234567890abcdef_ en __secret_1234567890abcdefghij__",
                &["ntn_1234567890abcdef", "secret_1234567890abcdefghij"][..],
            ),
            (
                "Alex\n_ghp_synthetic1234567890_ en __eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTYifQ.sig12345678__.",
                &["ghp_synthetic1234567890", "eyJhbGciOiJIUzI1NiJ9"][..],
            ),
            (
                "Alex\npassword=ghp_synthetic1234567890:secondarySuffix",
                &["ghp_synthetic1234567890", "secondarySuffix"][..],
            ),
            (
                "Alex\nhttps://example.test/ghp_synthetic1234567890/ASIAIOSFODNN7EXAMPLE",
                &["ghp_synthetic1234567890", "ASIAIOSFODNN7EXAMPLE"][..],
            ),
            (
                "Alex\nAKIAIOSFODNN7EXAMPLE-prod en AKIAIOSFODNN7EXAMPLE_prod en AKIAIOSFODNN7EXAMPLE-task-prod",
                &["AKIAIOSFODNN7EXAMPLE"][..],
            ),
            (
                "Alex\nAWS_ACCESS_KEY_ID=AKIAIOSFODNN7EXAMPLE\nAWS_SECRET_ACCESS_KEY=wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
                &[
                    "AKIAIOSFODNN7EXAMPLE",
                    "wJalrXUtnFEMI",
                    "bPxRfiCYEXAMPLEKEY",
                ][..],
            ),
            (
                "Alex\neyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTYifQ.sig12345678.",
                &["eyJhbGciOiJIUzI1NiJ9", "sig12345678"][..],
            ),
            (
                "Alex\npassword: \u{201C}firstCurly\"middleCurly\nsynthetic-tail-curly\u{201D}",
                &["firstCurly", "middleCurly", "synthetic-tail-curly"][..],
            ),
            (
                "Alex\npassword: \u{2018}firstSingle\u{2019}s\nsynthetic-tail-scurly\u{2019}",
                &["firstSingle", "synthetic-tail-scurly"][..],
            ),
            (
                "Alex\npassword:\n\n'firstBlank\nsynthetic-tail-blank'",
                &["firstBlank", "synthetic-tail-blank"][..],
            ),
            (
                "Alex\npassword:\u{00A0}'firstNbsp\nsynthetic-tail-nbsp'",
                &["firstNbsp", "synthetic-tail-nbsp"][..],
            ),
            (
                "Alex\npassword:\n\"firstLine\nsecondQuotedSecret444\"",
                &["firstLine", "secondQuotedSecret444"][..],
            ),
            (
                "Alex\nprivate_key:\n-----BEGIN RSA PRIVATE KEY-----\nMIIEBodySecret333\n-----END RSA PRIVATE KEY-----",
                &["MIIEBodySecret333"][..],
            ),
            (
                "Alex\nkey=\"-----BEGIN RSA PRIVATE KEY-----\\nInlineBody222\\n-----END RSA PRIVATE KEY-----\"\nWerkwijze\nHoud het simpel.",
                &["InlineBody222"][..],
            ),
            (
                "Alex\nBearer\nmultilineBearer999",
                &["multilineBearer999"][..],
            ),
            (
                "Alex\nAuthorization:\nBearer nestedAuth888",
                &["nestedAuth888"][..],
            ),
            (
                "Alex\nAuthorization:\nBearer\nthreeLineSecret777",
                &["threeLineSecret777"][..],
            ),
            (
                "Alex\nAuthorization\n:\nBearer\nfourLineSecret666",
                &["fourLineSecret666"][..],
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let p = temp_path(&format!("multiline-secret-{idx}"));
            let c = MemoryCache::new(Some(p.clone())).with_focus_aliases(test_aliases());
            assert_eq!(c.save_and_update(sample), Ok(true));
            let b = c.backend_text_on(day).unwrap();
            let s = fs::read_to_string(&p).unwrap();
            for output in [b.as_str(), s.as_str()] {
                for secret in forbidden_parts {
                    assert!(!output.contains(secret), "leaked {secret} in:\n{output}");
                }
            }
            if sample.contains("Werkwijze\nHoud het simpel.") {
                assert!(b.contains("Werkwijze\nHoud het simpel."), "{b}");
                assert!(s.contains("Werkwijze\nHoud het simpel."), "{s}");
            }
            if sample.ends_with("__.") {
                assert!(b.ends_with("__."), "{b}");
                assert!(s.trim_end().ends_with("__."), "{s}");
            } else if sample.ends_with("sig12345678.") {
                assert!(b.ends_with("[verborgen]."), "{b}");
                assert!(s.trim_end().ends_with("[verborgen]."), "{s}");
            } else if sample.contains("AKIAIOSFODNN7EXAMPLE-prod") {
                assert!(
                    b.contains(
                        "[verborgen]-prod en [verborgen]_prod en [verborgen]-task-prod"
                    ),
                    "{b}"
                );
                assert!(
                    s.contains(
                        "[verborgen]-prod en [verborgen]_prod en [verborgen]-task-prod"
                    ),
                    "{s}"
                );
            }
            // Reloading the saved redacted file must be strictly idempotent
            // (no `[verborgen]]` drift on reload).
            let reloaded = MemoryCache::new(Some(p.clone())).with_focus_aliases(test_aliases());
            assert!(reloaded.load_from_disk());
            assert_eq!(reloaded.backend_text_on(day).as_deref(), Some(b.as_str()));
            assert_eq!(reloaded.save_and_update(&s), Ok(false));
            let _ = fs::remove_dir_all(p.parent().unwrap());
        }

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn atomic_write_creates_dirs_updates_file_and_leaves_no_temp_files() {
        let path = temp_path("atomic").join("nested").join("memory.md");
        let cache = MemoryCache::new(Some(path.clone())).with_focus_aliases(test_aliases());
        assert_eq!(cache.save_and_update(EXAMPLE_OWNER_MEMORY), Ok(true));
        // Second identical save reports no change.
        assert_eq!(cache.save_and_update(EXAMPLE_OWNER_MEMORY), Ok(false));

        let parent = path.parent().unwrap();
        let entries: Vec<String> = fs::read_dir(parent)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["memory.md"]);

        // Fresh cache loads the persisted file cleanly.
        let reloaded = MemoryCache::new(Some(path.clone())).with_focus_aliases(test_aliases());
        assert!(reloaded.load_from_disk());
        assert_eq!(
            reloaded.backend_text_on(CalendarDate::new(2026, 12, 17).unwrap()),
            cache.backend_text_on(CalendarDate::new(2026, 12, 17).unwrap())
        );

        let _ = fs::remove_dir_all(parent.parent().unwrap().parent().unwrap());
    }

    #[tokio::test]
    async fn real_notion_token_only_goes_to_api_notion_com() {
        let store = Arc::new(MemoryStore::default());
        store.set(KEY_NOTION, "ntn_real_keychain_secret").unwrap();

        let official = NotionSyncSettings {
            page_id: Some(TEST_NOTION_PAGE_ID.into()),
            api_base: "https://api.notion.com".into(),
            env_token: None,
        };
        assert!(official.sends_real_token());
        assert_eq!(
            official.resolve_token(store.clone()).await.as_deref(),
            Some("ntn_real_keychain_secret")
        );

        // Local loopback mock never reads Keychain and never sends env_token.
        let loopback = NotionSyncSettings {
            page_id: Some(TEST_NOTION_PAGE_ID.into()),
            api_base: "http://127.0.0.1:18123".into(),
            env_token: Some("ntn_real_env_secret".into()),
        };
        assert!(!loopback.sends_real_token());
        assert!(loopback.is_loopback_mock());
        assert_eq!(
            loopback.resolve_token(store.clone()).await.as_deref(),
            Some(MOCK_NOTION_TOKEN)
        );

        // Untrusted / spoofed hosts never get any token.
        for bad_base in [
            "http://api.notion.com",
            "https://api.notion.com.evil.test",
            "https://api.notion.com@evil.test",
            "https://evil.test/?x=api.notion.com",
            "http://127.0.0.1@evil.test",
        ] {
            let bad = NotionSyncSettings {
                page_id: Some(TEST_NOTION_PAGE_ID.into()),
                api_base: bad_base.into(),
                env_token: Some("ntn_real_env_secret".into()),
            };
            assert!(!bad.sends_real_token(), "{bad_base}");
            assert_eq!(bad.resolve_token(store.clone()).await, None, "{bad_base}");
        }
    }

    #[tokio::test]
    async fn notion_http_mock_fetches_paginated_blocks_and_saves_atomically() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let mut seen_requests = Vec::new();
            for page in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                seen_requests.push(req);

                let body = if page == 0 {
                    serde_json::json!({
                        "object": "list",
                        "results": [
                            {
                                "type": "paragraph",
                                "paragraph": {
                                    "rich_text": [{"plain_text": "Alex Example | Nederlands | Europe/Amsterdam"}]
                                }
                            },
                            {
                                "type": "paragraph",
                                "paragraph": {
                                    "rich_text": [{"plain_text": "Ik ben zelfstandig ontwerper."}]
                                }
                            },
                            {
                                "type": "heading_2",
                                "heading_2": {
                                    "rich_text": [{"plain_text": "Focus | Goals | 2026-12-17 t/m 2026-12-31"}]
                                }
                            },
                            {
                                "type": "paragraph",
                                "paragraph": {
                                    "rich_text": [{"plain_text": "Q4: QRT-retourflow en tidewater-pilot."}]
                                }
                            }
                        ],
                        "has_more": true,
                        "next_cursor": "cursor-page-2"
                    })
                    .to_string()
                } else {
                    serde_json::json!({
                        "object": "list",
                        "results": [
                            {
                                "type": "heading_2",
                                "heading_2": {
                                    "rich_text": [{"plain_text": "Bronnen"}]
                                }
                            },
                            {
                                "type": "paragraph",
                                "paragraph": {
                                    "rich_text": [{
                                        "plain_text": "Start hier",
                                        "href": "https://app.notion.com/p/58ec3b601e73d2348ada6a0487f724c1"
                                    }]
                                }
                            }
                        ],
                        "has_more": false,
                        "next_cursor": null
                    })
                    .to_string()
                };

                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
            seen_requests
        });

        let path = temp_path("notion-mock");
        let cache =
            Arc::new(MemoryCache::new(Some(path.clone())).with_focus_aliases(test_aliases()));
        let settings = NotionSyncSettings {
            page_id: Some(TEST_NOTION_PAGE_ID.into()),
            api_base: format!("http://{addr}"),
            env_token: None,
        };
        let ok =
            sync_from_notion_once(cache.clone(), &settings, Arc::new(MemoryStore::default())).await;
        assert!(ok);

        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 2);
        assert!(
            requests[0].starts_with(&format!(
                "GET /v1/blocks/{TEST_NOTION_PAGE_ID}/children?page_size=100 "
            )),
            "{}",
            requests[0]
        );
        assert!(
            requests[0]
                .to_ascii_lowercase()
                .contains(&format!("authorization: bearer {MOCK_NOTION_TOKEN}"))
        );
        assert!(
            requests[0]
                .to_ascii_lowercase()
                .contains(&format!("notion-version: {NOTION_VERSION}"))
        );
        assert!(requests[1].contains("start_cursor=cursor-page-2"));

        let day = CalendarDate::new(2026, 12, 17).unwrap();
        let text = cache.backend_text_on(day).unwrap();
        assert!(text.contains("Alex Example | Nederlands | Europe/Amsterdam"));
        assert!(text.contains(
            "## Focus | Goals | 2026-12-17 t/m 2026-12-31\nQ4: QRT-retourflow en tidewater-pilot."
        ));
        assert!(
            text.contains("Start hier https://app.notion.com/p/58ec3b601e73d2348ada6a0487f724c1")
        );
        assert_eq!(
            cache.live_focus_line_on(day).as_deref(),
            Some("Q4: QRT-retourflow en tidewater-pilot.")
        );
        assert_eq!(
            cache.focus_projects_on(day),
            vec![
                "QRT",
                "juniper.example",
                "Sparrow",
                "atlas",
                "atlas-lumen-nwd",
                "tidewater",
            ]
        );

        let disk = fs::read_to_string(&path).unwrap();
        assert!(disk.contains("Q4: QRT-retourflow en tidewater-pilot."));

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn notion_incomplete_pagination_or_missing_results_preserves_valid_memory() {
        let day = CalendarDate::new(2026, 12, 17).unwrap();
        let path = temp_path("notion-incomplete");
        let cache =
            Arc::new(MemoryCache::new(Some(path.clone())).with_focus_aliases(test_aliases()));
        assert_eq!(cache.save_and_update(EXAMPLE_OWNER_MEMORY), Ok(true));
        let original = cache.backend_text_on(day).unwrap();

        // Case 1: has_more=true with null next_cursor
        // Case 2: response missing `results` array
        // Case 3: response missing `has_more` field
        // Case 4: response with non-boolean `has_more`
        // Case 5: has_more=true past MAX_NOTION_PAGES
        let cases: Vec<Vec<String>> = vec![
            vec![
                serde_json::json!({
                    "object": "list",
                    "results": [{ "type": "paragraph", "paragraph": { "rich_text": [{"plain_text": "Deel 1"}] } }],
                    "has_more": true,
                    "next_cursor": null
                })
                .to_string(),
            ],
            vec![
                serde_json::json!({
                    "object": "list",
                    "has_more": false
                })
                .to_string(),
            ],
            vec![
                serde_json::json!({
                    "object": "list",
                    "results": [{ "type": "paragraph", "paragraph": { "rich_text": [{"plain_text": "Zonder has_more"}] } }]
                })
                .to_string(),
            ],
            vec![
                serde_json::json!({
                    "object": "list",
                    "results": [{ "type": "paragraph", "paragraph": { "rich_text": [{"plain_text": "Verkeerde has_more"}] } }],
                    "has_more": "false"
                })
                .to_string(),
            ],
            (0..MAX_NOTION_PAGES)
                .map(|i| {
                    serde_json::json!({
                        "object": "list",
                        "results": [{ "type": "paragraph", "paragraph": { "rich_text": [{"plain_text": format!("Blok {i}")}] } }],
                        "has_more": true,
                        "next_cursor": format!("cur-{i}")
                    })
                    .to_string()
                })
                .collect(),
        ];

        for bodies in cases {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                for body in bodies {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let mut buf = vec![0u8; 4096];
                    let _ = stream.read(&mut buf).await.unwrap();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    stream.write_all(response.as_bytes()).await.unwrap();
                }
            });
            let settings = NotionSyncSettings {
                page_id: Some(TEST_NOTION_PAGE_ID.into()),
                api_base: format!("http://{addr}"),
                env_token: None,
            };
            let ok =
                sync_from_notion_once(cache.clone(), &settings, Arc::new(MemoryStore::default()))
                    .await;
            assert!(!ok);
            server.await.unwrap();
            assert_eq!(
                cache.backend_text_on(day).as_deref(),
                Some(original.as_str())
            );
            assert!(fs::read_to_string(&path).unwrap().contains("Alex Example"));
        }

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn notion_chunked_oversized_response_aborts_and_preserves_valid_memory() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let _ = stream.read(&mut buf).await.unwrap();
            // Send a chunked response (no Content-Length) exceeding MAX_NOTION_RESPONSE_BYTES.
            let _ = stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                )
                .await;
            let chunk_data = "a".repeat(64 * 1024);
            let chunk_frame = format!("{:x}\r\n{chunk_data}\r\n", chunk_data.len());
            for _ in 0..10 {
                if stream.write_all(chunk_frame.as_bytes()).await.is_err() {
                    break;
                }
            }
            let _ = stream.write_all(b"0\r\n\r\n").await;
        });

        let path = temp_path("notion-chunked-oversized");
        let cache =
            Arc::new(MemoryCache::new(Some(path.clone())).with_focus_aliases(test_aliases()));
        assert_eq!(cache.save_and_update(EXAMPLE_OWNER_MEMORY), Ok(true));

        let settings = NotionSyncSettings {
            page_id: Some(TEST_NOTION_PAGE_ID.into()),
            api_base: format!("http://{addr}"),
            env_token: None,
        };
        let ok =
            sync_from_notion_once(cache.clone(), &settings, Arc::new(MemoryStore::default())).await;
        assert!(!ok);
        server.await.unwrap();

        let day = CalendarDate::new(2026, 12, 17).unwrap();
        assert!(cache.backend_text_on(day).unwrap().contains("Alex Example"));
        assert!(fs::read_to_string(&path).unwrap().contains("Alex Example"));

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn notion_memory_sync_defers_while_call_is_active_and_resumes_on_idle() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let server_hits = hits.clone();

        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            server_hits.fetch_add(1, Ordering::SeqCst);
            let mut buf = vec![0u8; 4096];
            let _ = stream.read(&mut buf).await;
            let body = serde_json::json!({
                "results": [{
                    "type": "paragraph",
                    "paragraph": {
                        "rich_text": [{ "plain_text": "Alex Example | Nederlands | Focus: T3 Voice" }]
                    }
                }],
                "has_more": false,
                "next_cursor": null
            })
            .to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
        });

        let path = temp_path("notion-deferred-during-call");
        let cache =
            Arc::new(MemoryCache::new(Some(path.clone())).with_focus_aliases(test_aliases()));
        let call_active = Arc::new(AtomicBool::new(true));
        let coordinator = MemorySyncCoordinator::with_call_active(call_active.clone());
        let settings = NotionSyncSettings {
            page_id: Some(TEST_NOTION_PAGE_ID.into()),
            api_base: format!("http://{addr}"),
            env_token: None,
        };
        let (focus_tx, mut focus_rx) = mpsc::unbounded_channel();

        coordinator.trigger(
            cache.clone(),
            settings,
            Arc::new(MemoryStore::default()),
            false,
            Some(focus_tx),
        );
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "Notion sync must not run while a call is active"
        );

        call_active.store(false, Ordering::SeqCst);
        assert!(coordinator.resume_if_paused());
        tokio::time::timeout(Duration::from_secs(3), focus_rx.recv())
            .await
            .expect("resumed Notion sync notifies focus change");
        server.await.unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(fs::read_to_string(&path).unwrap().contains("T3 Voice"));

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn inflight_notion_fetch_cancels_immediately_on_call_and_resumes_on_idle() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (first_accepted_tx, first_accepted_rx) = tokio::sync::oneshot::channel();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let server_hits = hits.clone();

        let server = tokio::spawn(async move {
            // Request 1: hold headers open indefinitely; client must cancel on call start.
            let (mut stream1, _) = listener.accept().await.unwrap();
            server_hits.fetch_add(1, Ordering::SeqCst);
            let mut buf = vec![0u8; 4096];
            let _ = stream1.read(&mut buf).await;
            let _ = first_accepted_tx.send(());
            let _ = stream1.read(&mut buf).await;

            // Request 2: must run automatically after the call returns to Idle.
            let (mut stream2, _) = listener.accept().await.unwrap();
            server_hits.fetch_add(1, Ordering::SeqCst);
            let _ = stream2.read(&mut buf).await;
            let body2 = serde_json::json!({
                "results": [{
                    "type": "paragraph",
                    "paragraph": {
                        "rich_text": [{ "plain_text": "Alex Example | Tweede hervatte sync" }]
                    }
                }],
                "has_more": false,
                "next_cursor": null
            })
            .to_string();
            let resp2 = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body2}",
                body2.len()
            );
            let _ = stream2.write_all(resp2.as_bytes()).await;
        });

        let path = temp_path("notion-cancel-inflight");
        let cache =
            Arc::new(MemoryCache::new(Some(path.clone())).with_focus_aliases(test_aliases()));
        let call_active = Arc::new(AtomicBool::new(false));
        let call_started = Arc::new(Notify::new());
        let coordinator =
            MemorySyncCoordinator::with_call_signal(call_active.clone(), call_started.clone());
        let settings = NotionSyncSettings {
            page_id: Some(TEST_NOTION_PAGE_ID.into()),
            api_base: format!("http://{addr}"),
            env_token: None,
        };
        let secrets: Arc<dyn SecretStore> = Arc::new(MemoryStore::default());

        // 1. Start an idle Notion fetch (blocked waiting for response headers).
        coordinator.trigger(cache.clone(), settings, secrets, false, None);
        first_accepted_rx.await.unwrap();
        assert!(coordinator.is_running());

        // 2. Call starts: in-flight Notion request must abort promptly (< 500 ms)
        //    and stash itself for Idle instead of overlapping the call.
        call_active.store(true, Ordering::SeqCst);
        call_started.notify_waiters();
        let cancel_deadline = tokio::time::Instant::now() + Duration::from_millis(500);
        while tokio::time::Instant::now() < cancel_deadline {
            if !coordinator.is_running() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            !coordinator.is_running(),
            "in-flight Notion fetch must cancel promptly when call starts"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // 3. Call returns to Idle: resume_if_paused runs request 2.
        call_active.store(false, Ordering::SeqCst);
        assert!(coordinator.resume_if_paused());
        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .expect("cancelled Notion sync must resume cleanly on Idle")
            .unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            if fs::read_to_string(&path)
                .unwrap_or_default()
                .contains("Tweede hervatte sync")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .contains("Tweede hervatte sync")
        );

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn deferred_notion_sync_resumes_after_synced_worker_exits() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (first_accepted_tx, first_accepted_rx) = tokio::sync::oneshot::channel();
        let (release_first_tx, release_first_rx) = tokio::sync::oneshot::channel();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let server_hits = hits.clone();

        let server = tokio::spawn(async move {
            let mut first_accepted_tx = Some(first_accepted_tx);
            let mut release_first_rx = Some(release_first_rx);
            for (idx, text) in [(1, "Eerste sync"), (2, "Deferred na synced")] {
                let (mut stream, _) = listener.accept().await.unwrap();
                server_hits.fetch_add(1, Ordering::SeqCst);
                let mut buf = vec![0u8; 4096];
                let _ = stream.read(&mut buf).await;
                if idx == 1 {
                    if let Some(tx) = first_accepted_tx.take() {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = release_first_rx.take() {
                        let _ = rx.await;
                    }
                }
                let body = serde_json::json!({
                    "results": [{
                        "type": "paragraph",
                        "paragraph": {
                            "rich_text": [{ "plain_text": format!("Alex Example | {text}") }]
                        }
                    }],
                    "has_more": false,
                    "next_cursor": null
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let path = temp_path("notion-deferred-after-synced");
        let cache =
            Arc::new(MemoryCache::new(Some(path.clone())).with_focus_aliases(test_aliases()));
        let call_active = Arc::new(AtomicBool::new(false));
        let coordinator = MemorySyncCoordinator::with_call_active(call_active.clone());
        let settings = NotionSyncSettings {
            page_id: Some(TEST_NOTION_PAGE_ID.into()),
            api_base: format!("http://{addr}"),
            env_token: None,
        };
        let secrets: Arc<dyn SecretStore> = Arc::new(MemoryStore::default());

        coordinator.trigger(
            cache.clone(),
            settings.clone(),
            secrets.clone(),
            false,
            None,
        );
        first_accepted_rx.await.unwrap();

        coordinator.stash_deferred(DeferredMemorySync {
            cache: cache.clone(),
            settings,
            secrets,
            reload_disk_first: false,
            on_focus_changed: None,
        });
        assert!(!coordinator.resume_if_paused());

        let _ = release_first_tx.send(());
        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .expect("deferred sync must run when Synced worker exits")
            .unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            if fs::read_to_string(&path)
                .unwrap_or_default()
                .contains("Deferred na synced")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .contains("Deferred na synced")
        );

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }
}
