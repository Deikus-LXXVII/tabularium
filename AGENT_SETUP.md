# Agent Setup Playbook

Follow these steps to install, verify, and wire Tabularium for an AI coding agent. Every command prints JSON.

## 1. Install

Client only (archiver, CLI, MCP client):

```bash
./install.sh
```

Memory server host (builds ONNX Runtime + USearch support):

```bash
./install.sh --server --with-token
```

## 2. Run the first snapshot and verify

```bash
tabularium run
tabularium doctor
```

In the `doctor` output, confirm:

- `"redact_ingest": true`
- `"detected_sources.dbs"` or `"detected_sources.files"` is greater than zero
- `"server_reachable": true` when a memory server is configured

## 3. Start the background watcher

```bash
tabularium install
```

The watcher reacts to session changes after a 180 s debounce and sweeps every 6 hours. Use `tabularium install --interval-mode` for a fixed schedule instead.

## 4. Wire the MCP client

```bash
tabularium setup-mcp --client claude
```

Paste the printed block into the agent's MCP configuration. Set `TABULARIUM_SERVER_URL` when the server runs on another host.

## 5. Verify the MCP tools

Call `memory_status`, then `memory_brief` with the current project name and task. A healthy setup returns about 1 KB of JSON with distilled cards, error fixes, hits and hot files.

## Rules for agents

- Start a task with `memory_brief(project, query)`; read `failed` entries before you retry an approach.
- Use `memory_search` with `messages_only=true` for conclusions and `mode="fts"` for exact symbols.
- Never print or store the token; it lives in `TABULARIUM_TOKEN`, `server.env` (mode 600), the macOS Keychain, or 1Password (set an `op://` reference, see "1Password" in the README).
