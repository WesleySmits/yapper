# `t3-mcp-tools.json`: provenance

`docs/t3-mcp-tools.json` is the answer of a T3 Code MCP server to
`initialize` and `tools/list`: the server's capabilities and its catalogue of
68 tools with their input and output schemas. It holds no threads, projects,
accounts, paths, tokens or other user data.

## Source

- Server: T3 Code `0.1.17-nightly.20261215.6253` (`serverInfo.version` in the
  file), MCP protocol `2025-06-18`.
- The release tag `v0.1.17-nightly.20261215.6253` is public in
  <https://github.com/pingdotgg/t3code> (commit `4e413bb4839c`). The tool names
  and descriptions in the file appear in that tag's `apps/server` and
  `packages` sources.
- License: MIT, Copyright (c) 2026 T3 Tools Inc. The notice is in
  [`THIRD_PARTY_NOTICES.md`](../THIRD_PARTY_NOTICES.md).

## Use

Test data only. `crates/t3/src/host/tests.rs` embeds it with `include_str!`
so the host is tested against a real catalogue. The app itself never reads it.

## Refreshing

Run T3 Code at the wanted version, connect any MCP client to its MCP endpoint,
and save the `initialize` result as `initialize` and the `tools/list` result's
`tools` array as `tools`, pretty-printed with one-space indentation. Then
update the version above and run `cargo test --offline --workspace --locked`.
Check the new file for user data before committing it.
