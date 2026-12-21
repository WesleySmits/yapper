# Pulse ranking reference fixtures (v1)

Machine-readable reference of the T3 Voice thread priority ranking as
implemented in `crates/t3/src/index.rs` of this repository. Its own test (below)
checks them, so every commit carries fixtures that match its code. A port of
the ranking proves parity by feeding every `<case>.input.json` to its own
implementation and comparing with `<case>.expected.json`.

All data is synthetic: ids, titles and project names are invented.

## Files

| File | Written by |
| --- | --- |
| `<case>.input.json` | hand-authored (synthetic) |
| `<case>.expected.json` | the Rust test, from the real ranking functions |
| `SHA256SUMS` | the Rust test; covers every `*.json` here (`shasum -a 256 -c SHA256SUMS`) |

The test is `crates/t3/src/index/pulse_fixtures.rs`. It fails when any
expected file or `SHA256SUMS` differs from what the code produces now.

```sh
# verify
cargo test -p t3voice-t3 --locked pulse_fixtures
# regenerate expected files + SHA256SUMS after an intentional ranking change
UPDATE_PULSE_FIXTURES=1 cargo test -p t3voice-t3 --locked pulse_fixtures
```

Inputs are never rewritten, with one exception: the card field and signal
that named the owner were renamed to `action_for_owner` and
`has_action_for_owner` (values and ranking unchanged). The Rust test still
reads the older card field name and proves it ranks identically; a card with
both names is refused. A new case is just a new `<case>.input.json` followed
by a regenerate.

## Input schema (`schema: "t3voice.pulse.v1"`)

Top level: `case` (must equal the file name stem), `description`, `now`,
`focus_projects` (array of strings), `threads` (array). Unknown fields are
rejected.

`now` is recorded for ports only. **The ranking reads no clock or other
ambient state**: it depends solely on the thread fields and `focus_projects`
below. No seam was added to production code.

Per thread (exactly the fields the ranking reads):

| Field | Meaning |
| --- | --- |
| `thread_id` | final tie-break |
| `project_id`, `project_name` | nullable; matched against `focus_projects` |
| `title` | not read by the ranking (only feeds the card fingerprint) |
| `status` | `completed`/`idle` = finished; `preparing`/`queued`/`starting`/`running`/`waiting` = active; `failed` = blocked. ASCII case-insensitive |
| `updated_at` | opaque string, compared as a string |
| `waiting_for_input` | live input request |
| `pending_question` | nullable; live input request when non-empty after trim |
| `latest_run_status` | nullable; `failed` (ASCII case-insensitive) = blocked |
| `pull_requests[]` | `number`, `state` (null = open; else open iff `open` ASCII case-insensitive), `checks`, `checks_unverified` |
| `card` | nullable AI card, see below |

`card`: `urgency` (`high`/`medium`/`low`), `action_for_owner` (nullable),
`waiting_for_answer`, `ready_for_review_or_settle`, `summarized_updated_at`,
`fingerprint_matches`.

A card is **fresh** iff `summarized_updated_at == updated_at` (exact string
equality, so `…00Z` ≠ `…00.000Z`) **and** its stored summary fingerprint equals
the thread's current one. The SHA-256 fingerprint is abstracted as the boolean
`fingerprint_matches`. Ports must take this boolean as input and must not compute the
fingerprint themselves: its byte layout is not part of this reference. A stale card is ignored entirely: urgency counts as
unscored (`medium` rank), and its flags and action are ignored.

## Expected schema

`order` (all thread ids, ranked), `top_five` (first `top_n` = 5 of `order`),
`threads[]` in ranked order with `position` (1-based), `band` + `band_slug`,
`tier` + `tier_slug`, `in_top_five`, and `signals`: the intermediate predicates
from the code (`urgency_rank`, `is_focus_project`, `has_action_for_owner`,
`updated_at`, `card_fresh`, `effective_urgency`, `has_live_input_request`,
`card_waiting_for_answer`, `card_ready_for_review_or_settle`,
`is_waiting_category`, `is_blocked_or_broken`, `is_review_category`,
`is_ready_for_review_or_merge`, `is_low_done_without_action`,
`is_finished_status`, `is_active_status`, `has_open_pr`,
`has_failing_pr_checks`). Files are pretty-printed JSON (2 spaces), UTF-8,
non-ASCII unescaped (control characters use JSON escapes), with a trailing newline.

## Bands (sort) and tiers (category)

Band is the first match, top to bottom (`rank_band`):

- band 7 `completed_low_no_action`: finished, no open PR, no live input, fresh card
  with `urgency=low`, not `waiting_for_answer`, no real action
- band 6 `other_open`: any other fresh `low` card (checked before everything below)
- band 1 `urgent_or_live_input`: fresh `high` card, or a live input request
- band 2 `waiting_answer_medium`: fresh card `waiting_for_answer`
- band 3 `blocked_business_or_focus`: blocked or broken
- band 4 `review_or_action`: finished with open PR, or card `ready_for_review_or_settle`, or a real action
- band 5 `focus_open`: focus project and (active status, open PR, real action, or fresh `medium` card)
- band 6 `other_open`: everything else

Tier (`priority_tier`), first match: low-done-without-action → `other`;
live input or card `waiting_for_answer` (any urgency) → `waiting`; blocked →
`blocked`; finished with open PR or `ready_for_review_or_settle` → `review`;
focus and (active, open PR, real action, `medium` or `high`) → `focus`;
else `other`. Tier ignores urgency `low` and does not use a plain action for
`review`, so band and tier can diverge (see `low_urgency`, `all_bands_and_tiers`).

"Blocked or broken": `status` or `latest_run_status` is `failed`, or any PR
that is open, has `checks_unverified=false` and `checks` in
`failing`/`failed`/`failure`/`error` (ASCII case-insensitive).

"Real action": fresh card whose `action_for_owner`, after Unicode trim and
then stripping every trailing `.` (no second trim, so `none .` is a real action), is non-empty and not (ASCII case-insensitive) one of
`geen`, `geen actie`, `geen actie nodig`, `geen actie vereist`,
`geen antwoord nodig`, `niets`, `niets nodig`, `none`, `no action`,
`no action needed`, `nothing`, `n/a`, `n.v.t`, `-`.

## Tie-break rules (in order, as implemented in `thread_sort_key`)

1. band ascending (1 … 7)
2. urgency rank ascending: fresh `high` = 0, fresh `medium` or no fresh card = 1, fresh `low` = 2
3. focus project first
4. real `action_for_owner` first
5. `updated_at` descending, compared as a raw string (byte order)
6. `thread_id` ascending, raw byte order
7. full-key ties (only possible with duplicate ids) keep input order (stable sort)

## Locale and Unicode notes

- No locale collation anywhere. String order is Rust `str` order = UTF-8 byte
  order = Unicode code-point order. JavaScript `<`/`localeCompare` differ:
  UTF-16 code-unit order puts astral characters (e.g. `😀`, U+1F600) before
  U+E000–U+FFFF (e.g. `Ａ`, U+FF21); see `unicode_titles_and_ids`. Upper-case
  ASCII sorts before lower-case (`tie-B` < `tie-a`), and digits compare
  character by character (`tie-10` < `tie-9`).
- `updated_at` is never parsed: `…10:00:00.500Z` < `…10:00:00Z` (`.` is 0x2E, `Z` is 0x5A,
  so the `Z` form ranks first in the descending order), offsets are
  not normalized, and `""` sorts last (see `timestamp_string_order`).
- Focus, status, PR state/checks and empty-action phrases fold **ASCII case
  only**: `AURORA labs` matches `Aurora Labs`, `caFé noël` matches `Café Noël`,
  but `CAFÉ NOËL` does not (É/Ë are not folded).
- Focus entries are trimmed (Unicode whitespace); empty entries never match.
  Thread project fields are not trimmed.
- `pending_question` and `action_for_owner` use Unicode whitespace trim
  (Rust `str::trim`, `White_Space` property): NBSP-only is empty, but a zero
  width space (U+200B) is not whitespace, so it counts as a live question.

## Cases

`empty`, `fewer_than_five`, `all_bands_and_tiers`, `identical_timestamp_ties`,
`unicode_titles_and_ids`, `low_urgency`, `errors_and_blocked`,
`focus_vs_nonfocus`, `stale_cards`, `done_low_without_action`,
`timestamp_string_order`, `mixed_30`.
