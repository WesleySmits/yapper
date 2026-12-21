# Shadow comparison with Brain (plan phase 07, step 1)

Voice keeps ranking threads itself. With the setting on, it also reads T3
Core's `GET /v1/overview` in the background and logs whether Core ranks the
same threads the same way. The comparison itself only logs counts.

## Core summaries

Set `T3VOICE_CORE_SUMMARIES=1` to replace local paid summarization with
Core cards during trusted index syncs. Grant Voice thread content access in
Core. Set `T3VOICE_CORE_ENVIRONMENT_ID` to the machine the Voice index
covers (defaults to `local` for summaries). This works independently of shadow
comparison. Voice requests up to 50 identifiers per batch, accepts current
cards only from the selected online, fully indexed source and uses its regular
thread data for missing cards or an unavailable Core. Turn the flag off to
resume local generation. Core cards use a separate cache context.

## Setting

| Variable | Default | Meaning |
| --- | --- | --- |
| `T3VOICE_CORE_SHADOW` | _(unset: off)_ | `1` turns the comparison on. Off: no client, no hook, no request. |
| `T3VOICE_CORE_URL` | `http://127.0.0.1:4317` | Core's base URL. Only `http://` to `127.0.0.1`, `[::1]` or `localhost` (pinned to 127.0.0.1) with an explicit port other than 0 (`:80` included; no port is refused) and no path; anything else turns the comparison off. |
| `T3VOICE_CORE_ENVIRONMENT_ID` | _(unset)_ | The T3 machine Voice's index covers; sent as `environmentId`. Unset: Core must report exactly one machine. |

## Credential

Core credential in Core's v1 shape, `t3c.c-<16 lowercase hex>.<43 base64url
characters>` (decision 0008), with scope `read`, stored in the
login Keychain under Voice's service (`T3VOICE_KEYCHAIN_SERVICE`,
[identity.md](identity.md)) with its own item
`t3-core-client-credential` (never the T3 Code or OpenAI item):

```sh
printf '%s' "$T3_CORE_CREDENTIAL" | t3-voice --set-core-credential
```

No credential, or one not in that shape: every comparison is
`not-comparable reason=credential-not-configured` and no request is sent.

## When it runs

- After every successful index refresh.
- Right after a changing tool call during a call. Voice does not re-read its
  index during a call, so this comparison is pinned to "Core moved since the
  last comparison" and Voice's side counts as stale: it reports
  `revision-unchanged` (Core has not caught up) or `voice-stale`.

Every request sends `Host: <host>:<port>` with the port always written
(`:80` too) and IPv6 in brackets, because Core accepts only that exact
Host.

One comparison at a time, in the background; triggers that arrive while one
runs collapse into one queued comparison (the latest kind wins). Connect
timeout 0.5 s, total 2 s, body at most 1 MiB.

## Voice's side

- The saved index snapshot, read without logging. Missing, unreadable,
  corrupt, of another schema version, never synced, with a sync time of 0 or
  more than 5 minutes in the future, or a failed load: the comparison is
  `not-comparable reason=voice-unavailable` and nothing is sent to Core. An
  empty but synced snapshot is compared.
- Ranked the way live `t3_triage` ranks it, with the same resolver: focus
  projects from one memory snapshot, scoped to the call's trust mode (memory
  focus only for verified OpenAI endpoints, otherwise `T3VOICE_FOCUS_PROJECTS`),
  and cards from another summarizer context expired before ranking.
- A changing tool call that lands while a comparison runs (snapshot read,
  credential lookup or request) makes that comparison
  `not-comparable reason=voice-stale`, and Core's revision it saw is not kept
  as the "before the change" revision for the next one.
- An index refresh makes Voice's side current again only when no changing
  tool call landed since that refresh started: a refresh that read T3 before
  a change and saved after it leaves Voice's side `voice-stale`. Voice keeps
  a change counter and the highest counter value a saved index is known to
  include (the value when its sync started; a refresh only raises it); its
  side is current only when the two are equal, so no ordering of a refresh
  and a change can mark a stale index current.

## Core's side

Only the fields the comparison reads are checked, against Core's v1 schema
(`contracts/v1/overview.response.schema.json`): environment, thread and
project ids `^[A-Za-z0-9][A-Za-z0-9._:-]{0,127}$`, `reason.code`
`^[a-z][a-z0-9-]{0,63}$`, `revision` 0 and `rank` 1 up to 2^53 − 1. Anything
outside that is `not-comparable reason=core-malformed`, as is any structure
that is not a JSON object (an array in its place) or a priority without the
`projectKey` property (`null` is accepted). Unknown fields and
unknown enum values (`state`, `coverage`, `scope`) are ignored, since Core's
contract is additive.

With `T3VOICE_CORE_ENVIRONMENT_ID` set, Core must report that machine as a
source and no other; otherwise `selection-environment`.
The selection is checked before the revision pin, so a wrong machine or
scope is reported as such even when Core's revision did not move.

## Log

One line per comparison, kinds and counts only:
`core-shadow: equal revision=… compared=…`,
`core-shadow: differing revision=… only_voice=… only_core=… order=… categories=… top_five=…`, or
`core-shadow: not-comparable reason=…`.

## Known mapping gaps

- Live briefing and triage both order threads with `ThreadIndex::sorted`
  after the same card expiry; the shadow compares that order. It does not
  apply their age labelling (a snapshot older than the freshness window is
  still compared) or the briefing's precomputed digest, which only feeds
  counts and close candidates.
- Voice ranks with its summary cards (urgency, waiting for an answer, action,
  ready for review), PR checks and run status. Core has no cards yet and
  guesses "waiting for input" from the thread status, so category and order
  differences are expected until Core ranks with the same inputs.
- Voice's focus projects are names and aliases from `memory.md`; Core's are
  project ids. Focus bands can differ for that reason alone.
- Voice's index excludes settled and snoozed threads per thread; Core hides
  snoozed projects. Membership can differ.
- Voice's index has no environment id per thread; ids are compared as thread
  ids within one machine.
