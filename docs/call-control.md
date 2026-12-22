# Call control for a local desktop frontend

A desktop frontend on the same Mac can start a Yapper call, show its state, mute it and hang up. Yapper keeps the microphone, the OpenAI key and the T3 Code access. The frontend gets none of them, and no captions or transcript.

The connection is off unless you name a session file:

```sh
T3VOICE_CONTROL_FILE=/path/to/private-folder/.yapper-session.json ./target/release/t3-voice --background
```

- `T3VOICE_CONTROL_FILE` is an absolute path in a folder that only you can open (`0700`). Yapper refuses any other folder and logs `call control: off`. The app itself keeps working.
- `--background` starts in the menu bar without a window. The menu or the Dock icon opens the window. It is optional and also works without call control.
- For an app bundle, use `open -g --env T3VOICE_CONTROL_FILE=<path> -a <Yapper.app> --args --background`. macOS ignores these options while that app already runs, so quit it first.

The file holds a port and a random token for this run: `{"port":49152,"session":"…"}`. Treat it as a credential: whoever reads it can start a **paid** call. It is `0600`, and quitting Yapper removes it. After a crash an old file can remain, but its token no longer works.

## Requests

Yapper listens on `127.0.0.1` only. Every request needs `Authorization: Bearer <session>` and the exact `Host`. An `Origin` other than `t3code://app` gets 403. The T3 Code desktop app strips its origin on loopback, so a missing one is accepted, but never without the token.

| Request | Body | Effect |
| --- | --- | --- |
| `GET /v1/call` | none | Current state |
| `POST /v1/call/start` | `{}` or `{"context":{"environmentId":"…","threadId":"…"}}` | Starts a call; 409 when one is already running |
| `POST /v1/call/mute` | `{"muted":true}` | Sets the microphone; no effect without a call |
| `POST /v1/call/end` | `{}` | Hangs up; no effect without a call |

Bodies are JSON (`Content-Type: application/json`) of at most 1 KiB, and unknown fields are refused. Each successful answer is the state:

```json
{"phase":"active","seconds":65,"muted":false,"status":"Listening","failed":false,"endingSoon":false,"context":null}
```

`phase` is `idle`, `connecting`, `active` or `ending`. `status` is one line in Yapper's own language. After a call, `seconds` holds its length. `endingSoon` is true while Yapper counts down to the end of a silent call. `context` is the thread the running call was started from, and `null` without one or without a call. It never changes during a call.

## Thread context

The two ids only tell the model which thread "this thread" means. They start no action: the prompt says to leave the thread alone until you ask for something, and the usual spoken confirmations still apply. Ids with spaces, line breaks or other text are refused, so the field cannot carry instructions.
