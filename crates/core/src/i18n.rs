//! Offline localization for Yapper across the 12 supported locales
//! (`nl`, `en`, `de`, `es`, `fr`, `ja`, `ko`, `pl`, `pt-BR`, `ru`, `sv`, `zh`).
//!
//! Precedence:
//! 1. `T3VOICE_LOCALE` environment variable (explicit override; unsupported values fall back to `en`).
//! 2. `locale` field in `~/.config/t3-voice/profile.json` (explicit profile setting).
//! 3. System language (POSIX `LANGUAGE`/`LC_ALL`/`LC_MESSAGES`/`LANG`, or macOS preferred languages when none of those are set).
//! 4. Fallback: `en`.
//!
//! All catalogs are embedded at compile time and parsed lazily once per locale
//! with zero disk I/O at startup. Missing keys fall back cleanly to `en`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, Ordering};

/// Explicit environment override for the active Voice locale.
pub const LOCALE_ENV: &str = "T3VOICE_LOCALE";

/// Every locale supported by Yapper (`nl` plus the 11 dashboard locales).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Locale {
    #[default]
    En = 0,
    Nl = 1,
    De = 2,
    Es = 3,
    Fr = 4,
    Ja = 5,
    Ko = 6,
    Pl = 7,
    PtBr = 8,
    Ru = 9,
    Sv = 10,
    Zh = 11,
}

impl Locale {
    /// Fallback locale when no configured or system locale matches.
    pub const FALLBACK: Self = Self::En;

    /// All 12 supported locales in canonical order.
    pub const ALL: [Self; 12] = [
        Self::En,
        Self::Nl,
        Self::De,
        Self::Es,
        Self::Fr,
        Self::Ja,
        Self::Ko,
        Self::Pl,
        Self::PtBr,
        Self::Ru,
        Self::Sv,
        Self::Zh,
    ];

    /// Canonical BCP-47 locale tag used in configuration, cache keys, and headers.
    pub const fn code(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::Nl => "nl",
            Self::De => "de",
            Self::Es => "es",
            Self::Fr => "fr",
            Self::Ja => "ja",
            Self::Ko => "ko",
            Self::Pl => "pl",
            Self::PtBr => "pt-BR",
            Self::Ru => "ru",
            Self::Sv => "sv",
            Self::Zh => "zh",
        }
    }

    const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            0 => Some(Self::En),
            1 => Some(Self::Nl),
            2 => Some(Self::De),
            3 => Some(Self::Es),
            4 => Some(Self::Fr),
            5 => Some(Self::Ja),
            6 => Some(Self::Ko),
            7 => Some(Self::Pl),
            8 => Some(Self::PtBr),
            9 => Some(Self::Ru),
            10 => Some(Self::Sv),
            11 => Some(Self::Zh),
            _ => None,
        }
    }

    /// Parses a BCP-47 or POSIX locale tag (such as `nl`, `nl-NL`, `nl_NL.UTF-8`,
    /// `pt-BR`, `pt_BR`, `zh-Hans-CN`, `en_US@euro`) into one of the 12 supported
    /// locales. Returns `None` for empty, malformed, `C`/`POSIX`, or unsupported tags.
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.len() > 32 || trimmed.chars().any(char::is_control) {
            return None;
        }
        // Strip POSIX `.encoding` and `@modifier` suffixes.
        let base = trimmed.split(['.', '@']).next().unwrap_or_default().trim();
        if base.is_empty() || base.eq_ignore_ascii_case("c") || base.eq_ignore_ascii_case("posix") {
            return None;
        }
        let mut subtags = base.split(['-', '_']);
        let primary = subtags.next()?;
        if primary.len() < 2
            || primary.len() > 3
            || !primary.bytes().all(|b| b.is_ascii_alphabetic())
        {
            return None;
        }
        for subtag in subtags {
            if subtag.is_empty()
                || subtag.len() > 8
                || !subtag.bytes().all(|b| b.is_ascii_alphanumeric())
            {
                return None;
            }
        }
        match primary.to_ascii_lowercase().as_str() {
            "en" => Some(Self::En),
            "nl" => Some(Self::Nl),
            "de" => Some(Self::De),
            "es" => Some(Self::Es),
            "fr" => Some(Self::Fr),
            "ja" => Some(Self::Ja),
            "ko" => Some(Self::Ko),
            "pl" => Some(Self::Pl),
            "pt" => Some(Self::PtBr),
            "ru" => Some(Self::Ru),
            "sv" => Some(Self::Sv),
            "zh" => Some(Self::Zh),
            _ => None,
        }
    }

    /// Resolves the effective locale from explicit config (`T3VOICE_LOCALE`,
    /// then `profile.json`), system languages, and finally `en`.
    pub fn resolve(
        env_override: Option<&str>,
        profile_locale: Option<Self>,
        system_languages: &[String],
    ) -> Self {
        if let Some(raw) = env_override.map(str::trim).filter(|v| !v.is_empty()) {
            return Self::parse(raw).unwrap_or(Self::FALLBACK);
        }
        if let Some(locale) = profile_locale {
            return locale;
        }
        for candidate in system_languages {
            if let Some(locale) = Self::parse(candidate) {
                return locale;
            }
        }
        Self::FALLBACK
    }

    /// Resolves the effective locale for the current process environment and
    /// optional profile locale.
    pub fn from_env_and_profile(profile_locale: Option<Self>) -> Self {
        let env_override = std::env::var(LOCALE_ENV).ok();
        let system = system_languages();
        Self::resolve(env_override.as_deref(), profile_locale, &system)
    }

    fn raw_catalog(self) -> &'static str {
        match self {
            Self::En => include_str!("../locales/en.json"),
            Self::Nl => include_str!("../locales/nl.json"),
            Self::De => include_str!("../locales/de.json"),
            Self::Es => include_str!("../locales/es.json"),
            Self::Fr => include_str!("../locales/fr.json"),
            Self::Ja => include_str!("../locales/ja.json"),
            Self::Ko => include_str!("../locales/ko.json"),
            Self::Pl => include_str!("../locales/pl.json"),
            Self::PtBr => include_str!("../locales/pt-BR.json"),
            Self::Ru => include_str!("../locales/ru.json"),
            Self::Sv => include_str!("../locales/sv.json"),
            Self::Zh => include_str!("../locales/zh.json"),
        }
    }
}

impl std::fmt::Display for Locale {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

const UNSET_LOCALE: u8 = u8::MAX;
static ACTIVE_LOCALE: AtomicU8 = AtomicU8::new(UNSET_LOCALE);

/// Sets the process-wide active locale (typically once at startup in `main`).
pub fn set_active_locale(locale: Locale) {
    ACTIVE_LOCALE.store(locale as u8, Ordering::SeqCst);
}

/// Returns the process-wide active locale, or [`Locale::FALLBACK`] (`en`) when
/// none has been initialized.
pub fn active_locale() -> Locale {
    Locale::from_u8(ACTIVE_LOCALE.load(Ordering::SeqCst)).unwrap_or(Locale::FALLBACK)
}

/// Collects system language preferences from POSIX environment variables,
/// falling back to macOS preferred languages when no POSIX locale variable is set.
pub fn system_languages() -> Vec<String> {
    let from_env = posix_languages_from(|name| std::env::var(name).ok());
    if !from_env.is_empty() {
        return from_env;
    }
    #[cfg(target_os = "macos")]
    {
        macos_preferred_languages()
    }
    #[cfg(not(target_os = "macos"))]
    {
        Vec::new()
    }
}

/// Pure helper extracting ordered POSIX locale candidates from an env lookup.
/// Returns a non-empty vector whenever any of `LANGUAGE`, `LC_ALL`,
/// `LC_MESSAGES`, or `LANG` is set (including `C`/`POSIX` so explicit POSIX
/// environments fall back to `en` instead of reading GUI preferences).
pub fn posix_languages_from<F>(mut var: F) -> Vec<String>
where
    F: FnMut(&str) -> Option<String>,
{
    let non_empty = |v: Option<String>| v.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
    let lc_all = non_empty(var("LC_ALL"));
    let lc_messages = non_empty(var("LC_MESSAGES"));
    let lang = non_empty(var("LANG"));
    let language = non_empty(var("LANGUAGE"));

    let primary_posix = lc_all
        .as_deref()
        .or(lc_messages.as_deref())
        .or(lang.as_deref());
    let is_c_posix = primary_posix.is_some_and(|v| {
        let base = v.split(['.', '@']).next().unwrap_or_default();
        base.eq_ignore_ascii_case("c") || base.eq_ignore_ascii_case("posix")
    });

    let mut out = Vec::new();
    if !is_c_posix && let Some(list) = language {
        for entry in list.split(':') {
            let trimmed = entry.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_owned());
            }
        }
    }
    for entry in [lc_all, lc_messages, lang].into_iter().flatten() {
        out.push(entry);
    }
    out
}

#[cfg(target_os = "macos")]
fn macos_preferred_languages() -> Vec<String> {
    use std::ffi::{CStr, c_char, c_void};

    type CFArrayRef = *const c_void;
    type CFStringRef = *const c_void;
    type CFIndex = isize;
    const UTF8_ENCODING: u32 = 0x0800_0100;

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFLocaleCopyPreferredLanguages() -> CFArrayRef;
        fn CFArrayGetCount(array: CFArrayRef) -> CFIndex;
        fn CFArrayGetValueAtIndex(array: CFArrayRef, idx: CFIndex) -> *const c_void;
        fn CFStringGetCString(
            string: CFStringRef,
            buffer: *mut c_char,
            buffer_size: CFIndex,
            encoding: u32,
        ) -> bool;
        fn CFRelease(cf: *const c_void);
    }

    // SAFETY: Standard CoreFoundation APIs; `languages` is released before returning.
    unsafe {
        let languages = CFLocaleCopyPreferredLanguages();
        if languages.is_null() {
            return Vec::new();
        }
        let count = CFArrayGetCount(languages);
        let mut out = Vec::with_capacity(count.max(0) as usize);
        let mut buf = [0 as c_char; 64];
        for i in 0..count {
            let item = CFArrayGetValueAtIndex(languages, i) as CFStringRef;
            if !item.is_null()
                && CFStringGetCString(item, buf.as_mut_ptr(), buf.len() as CFIndex, UTF8_ENCODING)
                && let Ok(text) = CStr::from_ptr(buf.as_ptr()).to_str()
                && !text.trim().is_empty()
            {
                out.push(text.trim().to_owned());
            }
        }
        CFRelease(languages);
        out
    }
}

type Catalog = BTreeMap<String, String>;

fn catalog_for(locale: Locale) -> &'static Catalog {
    static CATALOGS: [OnceLock<Catalog>; 12] = [const { OnceLock::new() }; 12];
    CATALOGS[locale as usize]
        .get_or_init(|| serde_json::from_str(locale.raw_catalog()).unwrap_or_default())
}

/// Looks up `key` in `primary`, falling back to `fallback` (and finally `key`)
/// when absent or blank.
pub fn lookup_in_catalogs<'a>(
    primary: &'a Catalog,
    fallback: &'a Catalog,
    key: &'a str,
) -> &'a str {
    primary
        .get(key)
        .map(String::as_str)
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            fallback
                .get(key)
                .map(String::as_str)
                .filter(|value| !value.trim().is_empty())
        })
        .unwrap_or(key)
}

/// Returns the localized template string for `key` in `locale`, falling back to
/// `en` (and finally `key`) if missing.
pub fn t(locale: Locale, key: &'static str) -> &'static str {
    let fallback = catalog_for(Locale::FALLBACK);
    if locale == Locale::FALLBACK {
        return lookup_in_catalogs(fallback, fallback, key);
    }
    lookup_in_catalogs(catalog_for(locale), fallback, key)
}

/// Single-pass placeholder substitution for `{name}` tokens.
///
/// Values inserted from `args` are never re-scanned for placeholders, so user
/// content containing `{status}` or `{owner}` stays verbatim.
pub fn format_template(template: &str, args: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let after_open = &rest[open + 1..];
        if let Some(close) = after_open.find('}') {
            let name = &after_open[..close];
            let valid_name =
                !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
            if valid_name && let Some((_, value)) = args.iter().find(|(k, _)| *k == name) {
                out.push_str(value);
                rest = &after_open[close + 1..];
                continue;
            }
        }
        out.push('{');
        rest = after_open;
    }
    out.push_str(rest);
    out
}

/// Looks up `key` in `locale` (with `en` fallback) and formats placeholders in a
/// single pass.
pub fn tf(locale: Locale, key: &'static str, args: &[(&str, &str)]) -> String {
    format_template(t(locale, key), args)
}

/// Extracts all `{placeholder}` names from a template string.
pub fn extract_placeholders(template: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        let after_open = &rest[open + 1..];
        if let Some(close) = after_open.find('}') {
            let name = &after_open[..close];
            if !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                out.insert(name.to_owned());
                rest = &after_open[close + 1..];
                continue;
            }
        }
        rest = after_open;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_12_canonical_and_regional_locale_tags() {
        let cases = [
            ("en", Some(Locale::En)),
            ("en-US", Some(Locale::En)),
            ("en_GB.UTF-8", Some(Locale::En)),
            ("nl", Some(Locale::Nl)),
            ("nl-NL", Some(Locale::Nl)),
            ("nl_BE@euro", Some(Locale::Nl)),
            ("de", Some(Locale::De)),
            ("de-DE", Some(Locale::De)),
            ("es", Some(Locale::Es)),
            ("es-419", Some(Locale::Es)),
            ("fr", Some(Locale::Fr)),
            ("fr_CA.UTF-8", Some(Locale::Fr)),
            ("ja", Some(Locale::Ja)),
            ("ja-JP", Some(Locale::Ja)),
            ("ko", Some(Locale::Ko)),
            ("ko_KR.UTF-8", Some(Locale::Ko)),
            ("pl", Some(Locale::Pl)),
            ("pl-PL", Some(Locale::Pl)),
            ("pt-BR", Some(Locale::PtBr)),
            ("pt_br", Some(Locale::PtBr)),
            ("pt", Some(Locale::PtBr)),
            ("ru", Some(Locale::Ru)),
            ("ru-RU", Some(Locale::Ru)),
            ("sv", Some(Locale::Sv)),
            ("sv-SE", Some(Locale::Sv)),
            ("zh", Some(Locale::Zh)),
            ("zh-CN", Some(Locale::Zh)),
            ("zh-Hans-CN", Some(Locale::Zh)),
            ("C", None),
            ("POSIX", None),
            ("C.UTF-8", None),
            ("it-IT", None),
            ("", None),
            ("   ", None),
            ("nl;rm -rf /", None),
            ("nl\nfoo", None),
        ];
        for (raw, expected) in cases {
            assert_eq!(Locale::parse(raw), expected, "raw={raw:?}");
        }
    }

    #[test]
    fn resolution_precedence_prefers_env_then_profile_then_system_then_en() {
        let sys_de = vec!["de-DE".into(), "nl-NL".into()];
        let sys_unsupported = vec!["it-IT".into(), "ar-SA".into()];

        // 1. Explicit env beats profile and system.
        assert_eq!(
            Locale::resolve(Some("ja"), Some(Locale::Nl), &sys_de),
            Locale::Ja
        );
        // Unsupported explicit env falls back to en (does not leak system).
        assert_eq!(
            Locale::resolve(Some("it-IT"), Some(Locale::Nl), &sys_de),
            Locale::En
        );
        // Blank env is ignored.
        assert_eq!(
            Locale::resolve(Some("  "), Some(Locale::Nl), &sys_de),
            Locale::Nl
        );
        // 2. Profile beats system.
        assert_eq!(
            Locale::resolve(None, Some(Locale::PtBr), &sys_de),
            Locale::PtBr
        );
        // 3. System language is used in preference order when no explicit config exists.
        assert_eq!(
            Locale::resolve(
                None,
                None,
                &["it-IT".into(), "nl-NL".into(), "en-US".into()]
            ),
            Locale::Nl
        );
        // 4. Unsupported or empty system languages fall back to en.
        assert_eq!(Locale::resolve(None, None, &sys_unsupported), Locale::En);
        assert_eq!(Locale::resolve(None, None, &[]), Locale::En);
    }

    #[test]
    fn posix_env_extraction_respects_c_posix_and_language_list() {
        let langs = posix_languages_from(|k| match k {
            "LANGUAGE" => Some("it:sv:en".into()),
            "LANG" => Some("nl_NL.UTF-8".into()),
            _ => None,
        });
        assert_eq!(Locale::resolve(None, None, &langs), Locale::Sv);

        // LC_ALL=C overrides LANGUAGE and falls back to en.
        let c_langs = posix_languages_from(|k| match k {
            "LANGUAGE" => Some("nl".into()),
            "LC_ALL" => Some("C".into()),
            _ => None,
        });
        assert!(!c_langs.is_empty());
        assert_eq!(Locale::resolve(None, None, &c_langs), Locale::En);
    }

    #[test]
    fn single_pass_formatting_never_reinterprets_user_content_as_placeholders() {
        let formatted = format_template(
            "Thread {title}: {question}",
            &[
                ("title", "Fix {question} bug"),
                ("question", "Use {title} literal"),
            ],
        );
        assert_eq!(formatted, "Thread Fix {question} bug: Use {title} literal");
    }

    #[test]
    fn missing_or_empty_translations_fall_back_to_english_then_key() {
        let mut en = BTreeMap::new();
        en.insert("a".into(), "Hello {name}".into());
        en.insert("b".into(), "Fallback text".into());
        let mut partial = BTreeMap::new();
        partial.insert("a".into(), "Hallo {name}".into());
        partial.insert("b".into(), "   ".into());

        assert_eq!(lookup_in_catalogs(&partial, &en, "a"), "Hallo {name}");
        assert_eq!(lookup_in_catalogs(&partial, &en, "b"), "Fallback text");
        assert_eq!(
            lookup_in_catalogs(&partial, &en, "missing.key"),
            "missing.key"
        );
    }

    #[test]
    fn all_twelve_catalogs_are_complete_and_preserve_placeholders_and_tokens() {
        let expected_codes: BTreeSet<&str> = [
            "nl", "en", "de", "es", "fr", "ja", "ko", "pl", "pt-BR", "ru", "sv", "zh",
        ]
        .into_iter()
        .collect();
        let actual_codes: BTreeSet<&str> = Locale::ALL.iter().map(|l| l.code()).collect();
        assert_eq!(actual_codes, expected_codes);
        for locale in Locale::ALL {
            assert_eq!(Locale::parse(locale.code()), Some(locale));
        }

        let en = catalog_for(Locale::En);
        assert!(en.len() >= 400, "unexpectedly small catalog: {}", en.len());
        let en_keys: BTreeSet<&String> = en.keys().collect();

        // Technical identifiers, branding, flags, env vars, tool names and
        // OpenAI policy headings that must remain verbatim whenever present in `en`.
        let verbatim_tokens = [
            "Yapper",
            "T3 Code",
            "Brain",
            "GPT-Live",
            "T3VOICE_LOCALE",
            "T3VOICE_PROFILE_PATH",
            "T3VOICE_TRACE_ARGS=1",
            "profile.json",
            "<owner_memory>",
            "</owner_memory>",
            "t3_triage",
            "t3_thread_list",
            "t3_thread_read",
            "pull_request_read",
            "action_for_owner",
            "waiting_for_answer",
            "ready_for_review_or_settle",
            "--profile-status",
            "--migrate-profile",
            "--set-openai-key",
            "--delete-openai-key",
            "--set-notion-token",
            "--delete-notion-token",
            "--t3-login",
            "--t3-logout",
            "--t3-status",
            "--menubar-check",
            "--call-check",
            "--help",
            "## Response style",
            "## Routing to the backend",
            "## While waiting",
            "## Speaking backend results",
            "## Unsolicited updates",
        ];

        for locale in Locale::ALL {
            let catalog = catalog_for(locale);
            let keys: BTreeSet<&String> = catalog.keys().collect();
            assert_eq!(
                keys,
                en_keys,
                "catalog key mismatch for locale {}",
                locale.code()
            );

            for (key, en_val) in en {
                let val = catalog
                    .get(key)
                    .unwrap_or_else(|| panic!("missing {key} in {}", locale.code()));
                assert!(
                    !val.trim().is_empty(),
                    "empty translation for {key} in {}",
                    locale.code()
                );
                assert_eq!(
                    extract_placeholders(val),
                    extract_placeholders(en_val),
                    "placeholder mismatch for {key} in {}",
                    locale.code()
                );
                for token in verbatim_tokens {
                    if en_val.contains(token) {
                        assert!(
                            val.contains(token),
                            "token {token:?} missing from {key} in {}",
                            locale.code()
                        );
                    }
                }
            }

            // Compact badge and whitespace-free triage tokens.
            let muted = t(locale, "menubar.badge.muted");
            assert!(
                muted.chars().count() <= 6,
                "menubar.badge.muted too long in {}: {muted:?}",
                locale.code()
            );
            for token_key in ["triage.token.checks_unverified", "triage.token.no_live_ci"] {
                let tok = t(locale, token_key);
                assert!(
                    !tok.chars().any(char::is_whitespace),
                    "{token_key} contains whitespace in {}: {tok:?}",
                    locale.code()
                );
            }

            // Backend instructions must carry the marker placeholders wired to T3Host.
            let backend = t(locale, "prompts.backend");
            for placeholder in ["{marker_confirm}", "{marker_dry_run}", "{marker_error}"] {
                assert!(
                    backend.contains(placeholder),
                    "prompts.backend in {} missing placeholder {placeholder}",
                    locale.code()
                );
            }

            // Branding: speaker label for assistant stays `T3`.
            assert_eq!(t(locale, "ui.speaker.assistant"), "Yapper");
        }
    }
}
