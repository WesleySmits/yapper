# Localization (Yapper)

Yapper supports 12 locales across its UI, menu bar, CLI, spoken replies, live and backend prompts, local thread summarizer, fallback texts, and user-facing status/error messages.

## Supported locales

| Code | Language |
| --- | --- |
| `nl` | Dutch (Nederlands) |
| `en` | English (default fallback) |
| `de` | German (Deutsch) |
| `es` | Spanish (Español) |
| `fr` | French (Français) |
| `ja` | Japanese (日本語) |
| `ko` | Korean (한국어) |
| `pl` | Polish (Polski) |
| `pt-BR` | Portuguese, Brazil (Português do Brasil) |
| `ru` | Russian (Русский) |
| `sv` | Swedish (Svenska) |
| `zh` | Chinese, Simplified (简体中文) |

Regional and POSIX variants normalize to their canonical code (for example `nl-NL`, `nl_BE.UTF-8` -> `nl`; `pt_br`, `pt` -> `pt-BR`; `zh-Hans-CN`, `zh_CN` -> `zh`; `en-US` -> `en`).

## Configuration and precedence

Voice resolves the active locale once at startup in strict priority order:

1. **`T3VOICE_LOCALE` environment variable** (highest precedence).
   - If set to a supported locale tag, that locale is used.
   - If set to an unsupported non-empty value, Voice falls back safely to `en` (it does not silently leak the system locale).
   - If unset or whitespace-only, resolution continues to step 2.
2. **Existing local profile (`profile.json`, optional `"locale"` field)**.
   - Path: `~/.config/t3-voice/profile.json` (or `T3VOICE_PROFILE_PATH`).
   - Example:
     ```json
     {
       "version": 1,
       "locale": "nl"
     }
     ```
   - Omitting `"locale"` keeps existing profiles fully valid; `{"version": 1}` continues to work unchanged.
   - An invalid `"locale"` rejects the profile cleanly (`ProfileError::InvalidLocale`) without echoing the rejected value in logs or CLI output.
   - To pin an existing Dutch installation explicitly regardless of macOS or shell locale changes, set `"locale": "nl"` in `profile.json` (or `T3VOICE_LOCALE=nl`).
3. **System language**.
   - First checks POSIX environment variables (`LC_ALL`, `LC_MESSAGES`, `LANG`, and `LANGUAGE` when the primary POSIX locale is not `C`/`POSIX`).
   - When no POSIX locale variable is set on macOS, reads `CFLocaleCopyPreferredLanguages()` in preference order and picks the first supported locale.
4. **Fallback**: `en`.

## Catalog layout and invariants

- Embedded UTF-8 JSON catalogs live in `crates/core/locales/<locale>.json` (`crates/core/src/i18n.rs`).
- Lookup falls back per key from the active catalog to `en`, and finally to the key itself if missing or blank.
- Placeholder formatting (`t3voice_core::tf` / `format_template`) is **single-pass**: substituted user content containing `{title}`, `{owner}`, or `{status}` is never re-parsed.
- Technical identifiers, branding, and user content stay intact across all 12 locales:
  - Branding: `Yapper`, `T3 Code`, `Brain`, `GPT-Live`, speaker label `Yapper`.
  - Technical keys: CLI flags (`--profile-status`, `--migrate-profile`, `--help`, ...), environment variable names (`T3VOICE_*`), tool names (`t3_triage`, `t3_thread_list`, `t3_thread_read`, `pull_request_read`), JSON schema fields (`action_for_owner`, `waiting_for_answer`, `ready_for_review_or_settle`), `<owner_memory>` fences, and required GPT-Live policy headings (`## Response style`, `## Routing to the backend`, `## While waiting`, `## Speaking backend results`, `## Unsolicited updates`).
  - User-provided project names, thread titles, questions, answers, and memory text are preserved verbatim.
- UI state transitions use typed enums (`StatusKind`, `Speaker`) rather than matching localized status text.
- Internal diagnostic log lines (`logln!`) and the mock-only developer self-check harness (`--menubar-check`) remain diagnostic/internal rather than localized user UI; they never log secrets, profile values, or private user content.

## Integration points

### 1. Brain (`/v1/thread-digests`)

- **Request contract preserved**: Core v1 `thread-digests.request.schema.json` enforces `"additionalProperties": false`, so Voice keeps the JSON request body strictly `{"threads": [...]}`. It also sends `Accept-Language: <locale>` (`crates/t3/src/core_api/client.rs`), which Core v1 ignores: Core writes cards in its own `T3_CORE_LOCALE`, so start Core with the same locale as Voice.
- **Response language verification** (`crates/t3/src/core_api/digests.rs`):
  - Voice reads only the contract field `digests[].card.locale` (optional, additive in Core v1): the locale Core stored the card in, spelled as one of the 12 canonical codes. Other fields that look like a language (`card.language`, `content.locale`, …) are not part of the contract and are ignored.
  - **Same language**: `card.locale` equals Voice's locale code exactly (ASCII case aside, so `pt-BR`/`PT-BR`). The card is accepted and stamped with `Card.language = Some(code)`.
  - **Another language**: any other value, including regional or other spellings (`nl-NL`, `pt-PT`, `pt`, `zh-Hant`), an empty tag or a language Voice does not support. The card is skipped (`language_mismatches`), so Voice never speaks a summary in the wrong language; the thread falls back to its own data (last message snippet) or local summarization.
  - **No `card.locale` (Core before localization)**: those Cores wrote Dutch cards only. Accepted only when Voice runs in `nl`; skipped (`unspecified_language`) for every other locale.
- **Integration probe**: `cargo run -p t3voice-t3 --example core_digests_probe` reads one JSON step per stdin line and runs the real `CoreClient::summary_cards` and `ThreadIndex` card handling against a running Core, printing one JSON line per step. It never reads the Keychain; the credential comes from the step. The run 11.1 cross-repo test drives it.
- **Spoken language**. With Dutch or English selected, Yapper follows the speaker between Dutch and English during a call. An explicit language request takes priority. Short confirmations, technical terms and Brain results do not trigger a switch. The UI, greeting and summary selection still use the configured locale. Other locales keep their configured reply language. Preserve identifiers and quoted user content verbatim.

### 2. Local thread index & OpenAI summarizer

- `app/src/index_sync.rs` includes `locale.code()` in `summarizer_context_key(...)` for both Core digest mode (`digest-v1|<locale>`) and local OpenAI summarizer mode (`v2|<locale>`).
- Switching the Voice locale automatically invalidates cached summary cards from a different language on the next sync/triage pass without deleting thread metadata.
- `OpenAiSummarizer::with_locale(locale)` sends localized instructions and input labels so newly generated cards match the active locale.

### 3. Live session, T3Host, and T3 Code OAuth

- `LiveConfig.locale` drives session errors and the silent briefing-expiry notice.
- `T3Host::with_locale(locale)` aligns tool-result markers (`host.marker.confirm`, `host.marker.dry_run`, `host.marker.error`) with `prompts.backend` via placeholders so marker parsing never drifts across locales.
- T3 Code OAuth callback HTML sets `<html lang="<locale>">` and localized status copy.
- Silent startup briefings (`format_live_briefing_for_locale_and_context_at`) are verified across all 12 locales (including CJK and Cyrillic) to stay within `LIVE_BRIEFING_MAX_CHARS` (480 chars), `LIVE_BRIEFING_MAX_WEIGHT`, and GPT-Live's 500-byte `APPEND_TOKEN_BUDGET`.

## Offline verification

All localization checks run completely offline without microphone, Keychain, or network access:

```sh
cargo test --workspace --locked --offline
```

To inspect CLI output in a specific locale without touching real profiles or credentials:

```sh
T3VOICE_LOCALE=ja T3VOICE_PROFILE_PATH=/tmp/nonexistent-profile.json ./target/release/t3-voice --help
T3VOICE_LOCALE=pt-BR T3VOICE_PROFILE_PATH=/tmp/nonexistent-profile.json ./target/release/t3-voice --profile-status
```
