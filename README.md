# ader

A minimal, fast coding-agent harness in Rust with exactly **one tool: `codemode`**.
The model writes code; the code runs in a lean sandbox and calls every tool a
project or task needs. Tools are configured per project in `codemode.toml`.

ader is planned as a **backend for [draht](https://github.com/draht-dev/draht)**,
not a replacement: it speaks the draht RPC protocol and session format, while
draht keeps the TUI, router, workflows and extensions.

> Status: scaffold only. Analysis, architecture, sandbox choice and slices live
> in [draht-dev/ops#198](https://github.com/draht-dev/ops/issues/198).

## Planned shape (from the analysis)

- Single static binary, millisecond start, small RSS
- Agent loop + streaming providers (Anthropic, OpenAI-compatible, Bedrock)
- `codemode`: model JS runs in `rquickjs` with no capabilities beyond `tools.*`
- Tool host in Rust (fs, shell, http, MCP) with policy from `codemode.toml`
- Process sandbox: Landlock + seccomp (Linux), bubblewrap fallback, Seatbelt (macOS)
- Conformance tests shared with `draht/packages/codemode`

## Develop

```sh
nix develop        # or: direnv allow
cargo test
cargo run
```
