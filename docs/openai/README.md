# OpenAI API: where to read, and what Yapper relies on

This folder used to hold copies of OpenAI's developer documentation. Those
pages are OpenAI's text and are not redistributed here; read them at the
source. OpenAI changes them often, so the live page wins over anything below.

## Official sources

| Topic | Page |
| --- | --- |
| GPT-Live overview | <https://developers.openai.com/api/docs/guides/live> |
| Prompting GPT-Live | <https://developers.openai.com/api/docs/guides/live-prompting> |
| Delegation and tools | <https://developers.openai.com/api/docs/guides/live-delegation> |
| Session events and transcripts | <https://developers.openai.com/api/docs/guides/live-conversations> |
| Server WebSocket connections | <https://developers.openai.com/api/docs/guides/voice-websockets> |
| Sideband (server-side) controls | <https://developers.openai.com/api/docs/guides/voice-server-controls> |
| WebRTC connections | <https://developers.openai.com/api/docs/guides/voice-webrtc> |
| Primary WebSocket reference | <https://developers.openai.com/api/reference/resources/live/primary-websocket> |
| Sideband WebSocket reference | <https://developers.openai.com/api/reference/resources/live/sideband-websocket> |
| Model `gpt-live-1.1` | <https://developers.openai.com/api/docs/models/gpt-live-1.1> |
| Decisions API | <https://developers.openai.com/api/docs/guides/decisions> |
| Decisions from a voice session | <https://developers.openai.com/api/docs/guides/decisions-voice> |
| Responses API reference | <https://developers.openai.com/api/reference/responses/overview> |
| Documentation index | <https://developers.openai.com/llms.txt> |

Appending `.md` to a guide or reference URL returns its Markdown version.

## What this client uses

Only the parts below are implemented; the rest of the guides is unused.

### Primary WebSocket (`crates/live/src/protocol.rs`, `crates/live/src/session.rs`)

- Connects to `wss://api.openai.com/v1/live/sessions` with
  `Authorization: Bearer <project key>`. The key is never logged: the header
  is marked sensitive and `log` is compiled without `trace!`.
- Sends one `session.start` with the Live model, the conversation
  instructions, PCM audio (`audio/pcm` at `SAMPLE_RATE`, 24 kHz) and the
  output voice, and `delegation.type = "responses"` carrying the backend
  model, instructions, function tools, `tool_choice: "auto"` and parallel tool
  calls. An optional greeting goes in as a developer message in `input`.
- Client events: `session.input_audio.append` (base64 little-endian PCM16),
  `session.input_audio.mute` and `session.input_audio.unmute`,
  `session.thinking.append` and `session.commentary.append` for silent
  context, `response.item.create` with a `function_call_output`,
  `response.create` to let the backend continue, and `session.close`.
  Control events carry an `event_id`.
- Server events read: `session.started`, `session.output_audio.delta`,
  `session.input_transcript.delta`, `session.output_transcript.delta`,
  `session.delegation.created`, `response.event` (wrapping the Responses
  stream: `response.created`, `response.output_item.done` with function
  calls, `response.completed`, `response.incomplete`, `response.failed` and
  `error`), `session.usage.updated`, the `*.appended` acknowledgements,
  `session.closed` and `error`. Other events are ignored.

### Prompts (`app/src/prompts.rs`)

The Live instructions keep the three policy headings the prompting guide asks
for (`Backchannel policy`, `Interruption policy`, `Delegation policy`) and put
the T3 Code capabilities and handoff conditions under `Delegation policy`.
Detailed procedures stay in the backend instructions, as the guide
recommends.

### Decisions (`crates/live/src/decisions.rs`)

`POST {api_base}/v1/decisions` with bearer authentication and bounded, typed
questions. Model and question types follow the Decisions guide.

## Local mock

`tools/mock_openai.py` is a standard-library stand-in for the primary
WebSocket, the Decisions endpoint and the Responses calls the app makes. It
was written from the official pages above, independently of the Rust client,
and reports every protocol deviation it sees. When OpenAI changes the
protocol, update the mock from the live documentation first, then the client.
