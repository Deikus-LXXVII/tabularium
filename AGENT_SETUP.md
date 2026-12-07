# Agent Setup Playbook (`AGENT_SETUP.md`)

Follow these deterministic steps to install, verify, and wire Tabularium for an AI coding agent without guesswork. Every command outputs machine-readable JSON.

## 1. Install

```bash
./install.sh --server --with-token
```

For client-only installs (connecting to an existing remote `tabularium-server`), omit `--server`:

```bash
./install.sh
```

## 2. Run First Snapshot and Verify

```bash
tabularium run
tabularium doctor
```

Confirm in the `doctor` JSON output:
- `"redact_ingest": true`
- `"detected_sources.dbs"` or `"detected_sources.files"` > 0 (if agent sessions exist on this host)
- `"server_deps_ready": true` (if running the server locally)

## 3. Start Memory Server

Local single-machine mode (reads `~/.local/share/tabularium/sync/chunks` directly):

```bash
tabularium serve
```

Verify health:

```bash
tabularium memory-status
```

## 4. Register MCP Server

Generate the exact MCP config block:

```bash
tabularium setup-mcp --client generic
# or: tabularium setup-mcp --client claude
# or: tabularium setup-mcp --client codex
```

Smoke-test the stdio MCP protocol:

```bash
printf '{"jsonrpc":"2.0","id":1,"method":"tools/list"}\n' | tabularium-mcp
```

Expected: JSON-RPC response listing 7 tools (`memory_search`, `memory_thread`, `memory_status`, `memory_distilled`, `memory_error_fix`, `memory_analytics`, `memory_audit`).

## 5. Optional: Background Schedule & Auto-Update

```bash
tabularium install
tabularium update --enable-auto
```

## 6. Security Invariants

- Never commit `data/` or `server.env`.
- Never disable `TABULARIUM_REDACT_INGEST` unless explicitly instructed.
- Always set `TABULARIUM_TOKEN` before binding `TABULARIUM_HOST` to any non-loopback address.
- Never print `TABULARIUM_TOKEN` to stdout or logs; use macOS Keychain (`tabularium-token`) or a `chmod 600` env file.
