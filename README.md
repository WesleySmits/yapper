# Yapper

![Yapper](brand/banner.png)

> **Unofficial project.** Yapper is an independent project. It is not affiliated with, endorsed by or maintained by T3 Tools, Inc. T3 Code is made by T3 Tools, Inc. ([github.com/pingdotgg/t3code](https://github.com/pingdotgg/t3code)), which owns the T3 Code name and branding. Yapper talks to a T3 Code server only through T3's MCP interface. The one file it includes from T3 Code is listed in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

Yapper is a macOS app for spoken conversations about your T3 Code projects and threads. It streams your voice to OpenAI GPT-Live, and the model reads and acts on T3 Code through a fixed set of MCP tools. Actions that are hard to undo, such as merging a pull request, run only after you confirm them aloud.

[Language settings](docs/localization.md) cover 12 languages. Set `T3VOICE_LOCALE=nl` for Dutch. Match `T3_CORE_LOCALE` in Brain to reuse its summaries.

## Requirements

- macOS 15 or later.
- [rustup](https://rustup.rs). `rust-toolchain.toml` pins Rust 1.99.0 with rustfmt and clippy; rustup installs it on the first `cargo` command.
- A running T3 Code server with its MCP endpoint, by default `http://127.0.0.1:3773/mcp` (`T3VOICE_T3_ENDPOINT`).
- An OpenAI API key. Every real conversation, `--decisions-check` and summary is a **paid** OpenAI call.

## Build

```sh
cargo build --release --locked -p t3-voice
./target/release/t3-voice --help
```

The binary opens the window without arguments. The options in `--help` run headless checks and store credentials.

`scripts/build-app.sh` assembles `Yapper.app` in `target/release/`. It signs with the first Apple Development identity in your Keychain, or ad hoc without one, and it chooses a bundle ID and a Keychain service. Read [docs/identity.md](docs/identity.md) before you run it, especially when an earlier Yapper ran on the same macOS account.

## Set up credentials

Yapper keeps every credential in the login Keychain, under one service per installation. It reads keys only from standard input, never from arguments, and never prints them.

1. **Choose the Keychain service.** On an account where Yapper never ran, the default is `local.t3-voice`. Otherwise the commands below refuse until you choose; see [docs/identity.md](docs/identity.md). Use the same value for every command and for the app:

   ```sh
   export T3VOICE_KEYCHAIN_SERVICE=local.t3-voice
   ```

2. **Store the OpenAI API key.** In zsh, type or paste the key at the hidden prompt. It reaches the program through a pipe, not your shell history or the process list:

   ```zsh
   read -rs 'openai_key?OpenAI API key: ' && printf '%s' "$openai_key" | ./target/release/t3-voice --set-openai-key
   unset openai_key
   ./target/release/t3-voice --key-status
   ```

   `--key-status` prints the service and whether a key is present or missing, in the active language (`openai-key: present` in English), never the key itself. Empty input or input with spaces is refused before the Keychain is touched.

3. **Connect T3 Code.** `--t3-login` opens the browser for T3's OAuth approval and stores the grant in the Keychain. `--t3-check` then reads projects and threads, without changing anything:

   ```sh
   ./target/release/t3-voice --t3-login
   ./target/release/t3-voice --t3-check
   ```

4. **Optional.** `--set-notion-token` for a read-only Notion page as memory ([docs/memory.md](docs/memory.md)), a local profile ([docs/profile.md](docs/profile.md)) and `--set-core-credential` for Brain, a separate, unofficial companion ([docs/core-shadow.md](docs/core-shadow.md)). Each reads its value from standard input like step 2.

To remove a credential, delete its item with Keychain Access or `security delete-generic-password -s "$T3VOICE_KEYCHAIN_SERVICE" -a <item>`. The item names are in [docs/identity.md](docs/identity.md).

## Try it without paid calls

`tools/mock_openai.py` is a local stand-in for GPT-Live and the Decisions API (Python 3, standard library only). It replaces OpenAI, not T3 Code: a call still needs the T3 Code link from step 3. With a mock URL, Yapper sends a placeholder instead of the stored key.

Start the mock on a free port. `--port 0` picks one and prints `PORT <n>`. Then run a call without the window or audio devices, using that port:

```sh
python3 tools/mock_openai.py --port 0
# in a second terminal, with <n> from the mock's output:
T3VOICE_LIVE_URL=ws://127.0.0.1:<n>/v1/live/sessions \
T3VOICE_API_BASE=http://127.0.0.1:<n> \
T3VOICE_AUDIO=null \
  ./target/release/t3-voice --call-check 8
```

The mock serves one call and then prints a JSON report. `cargo test` runs the summarizer against the same mock without T3 Code.

## Tests

```sh
cargo fmt --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

Three tests need the real Keychain, audio devices or a running T3 Code and are marked `#[ignore]`.

## Privacy and costs

- During a conversation, your voice, the transcript and the tool results the model asks for go to OpenAI.
- Local call history is off by default. Set `T3VOICE_HISTORY=1` to keep the last 30 completed calls as private JSON files in `~/Library/Application Support/Yapper/History/`. They include transcript text, start time, duration, thread identifiers, tool names and audio underrun counts. Audio, raw tool arguments and tool results are excluded. Credential redaction is best effort. Treat the files as sensitive. Unset the variable and restart to stop recording. Delete the files to clear existing history.
- The app log in `~/Library/Logs/T3 Voice/` (the folder keeps its earlier name, so existing installations keep working) holds no keys, audio or transcript text by default. Tool arguments and an audio dump are off unless you turn them on; see [docs/diagnostics.md](docs/diagnostics.md).
- The OpenAI key is sent only over TLS to OpenAI's own host. A mock or any other URL gets a placeholder.

## Documentation

| Document | Content |
| --- | --- |
| [docs/identity.md](docs/identity.md) | Bundle ID, Keychain service, upgrades |
| [docs/profile.md](docs/profile.md) | Local profile outside Git |
| [docs/memory.md](docs/memory.md) | `memory.md` and the optional Notion sync |
| [docs/call-control.md](docs/call-control.md) | Start and control calls from a local desktop frontend |
| [docs/diagnostics.md](docs/diagnostics.md) | Logs, traces and privacy |
| [docs/core-shadow.md](docs/core-shadow.md) | Optional connection to Brain |
| [docs/openai/README.md](docs/openai/README.md) | The OpenAI protocol parts the client uses |
| [docs/t3-mcp-tools.md](docs/t3-mcp-tools.md) | Provenance of the T3 Code tool catalogue used in tests |

## License

[MIT](LICENSE). Third-party material and the licenses of the Rust crates are described in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md). A distributed binary or app bundle must include the notices its crates require; `scripts/build-app.sh` does not add them yet.
