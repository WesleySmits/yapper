# Third-party material

This repository contains one piece of third-party material verbatim and
builds on Rust crates from crates.io. The icons in `assets/` are
original artwork, including the C4 Yapper app and menu bar icons, and
the files in `fixtures/` are synthetic; no third-party source was found for
either.

## T3 Code MCP tool catalogue

`docs/t3-mcp-tools.json` is the tool catalogue of T3 Code
`0.1.17-nightly.20261215.6253`, from <https://github.com/pingdotgg/t3code>.
See [`docs/t3-mcp-tools.md`](docs/t3-mcp-tools.md).

```text
MIT License

Copyright (c) 2026 T3 Tools Inc.

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

## OpenAI documentation

Not included. [`docs/openai/README.md`](docs/openai/README.md) links to the
official pages and describes, in this project's own words, the parts of the
protocol the client uses.

## Rust crates

All dependencies resolve from crates.io (`Cargo.lock`); there are no Git or
path dependencies outside this workspace. Each crate keeps its own license,
which `cargo metadata --offline --locked --format-version 1` lists per package.
Most are MIT and/or Apache-2.0. Others in the macOS dependency graph include
BSD-2-Clause, BSD-3-Clause, ISC, Zlib, Unicode-3.0 (ICU4X),
CDLA-Permissive-2.0 (`webpki-roots`), bzip2-1.0.6 (`libbz2-rs-sys`) and
MPL-2.0 (`option-ext`, and `cbindgen` as a build tool). GPUI (`gpui-pre-*`,
from Zed) and `gpui-kit` are Apache-2.0.

Source checkouts carry no copies of these licenses. A distributed binary or
app bundle has to include the notices its crates require; `scripts/build-app.sh`
does not add them yet.
