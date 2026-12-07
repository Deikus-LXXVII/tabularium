# Tabularium

Self-hosted, secret-scrubbed session archive, hybrid vector + FTS5 memory server, and MCP toolkit for AI coding agents.

Tabularium captures local coding-agent sessions into a compact, deduplicated archive, strips credentials **before** anything enters the pipeline, indexes everything into an ONNX + SQLite FTS5 hybrid memory server, and exposes 7 MCP tools so your agents can recall past decisions, errors, and project state across tools and machines.

> **Disclaimer:** Tabularium is an independent, unofficial open-source project licensed under the MIT License. It is not affiliated with, sponsored by, or endorsed by T3 Tools, Inc., Anthropic, OpenAI, Google, or xAI. "T3 Code", "Claude Code", "Codex", "OpenCode", and other product names are trademarks of their respective owners.

## What You Get

- **Secret scrubbing at ingest (ON by default):** Credentials, API keys (Anthropic, OpenAI, Google, GitHub, AWS, Slack, Stripe, HuggingFace, Telegram, JWT, PEM private keys, Basic Auth URLs, Bearer headers, generic `*_TOKEN`/`*_SECRET` assignments) are redacted *before* writing to SQLite, text archives, chunk exports, or embeddings. Secret filenames (`.env*`, `*.pem`, `*.key`, `*credentials*`, `rclone.conf`) are skipped automatically.
- **Multi-agent session archiving:** Incremental versioned capture for T3 Code, Claude Code, Codex, OpenCode, Gemini/Antigravity, and Grok sessions with zstd + delta compression.
- **Hybrid semantic + FTS5 memory server (`tabularium-server`):** Runs locally out of the box (no VPS or cloud required) or on a remote Linux server via `rclone` or Docker. Uses INT8 ONNX `google/embeddinggemma-300m` (512-dim MRL) + USearch HNSW + SQLite FTS5 with Reciprocal Rank Fusion.
- **Intelligence layer:**
  - Distilled thread summary cards (goal, decisions, outcomes, touched files) and per-project passports.
  - Extracted `(error symptom -> candidate fix)` index across past sessions.
  - Per-model and per-project benchmark telemetry (runs, tool failure rates, user pushbacks) + eval-set exporter.
  - Weekly automated compliance and recurring-error audit (`tabularium-audit` + `systemd` timer).
- **7 MCP tools (`tabularium-mcp`):** `memory_search`, `memory_thread`, `memory_status`, `memory_distilled`, `memory_error_fix`, `memory_analytics`, `memory_audit`.
- **Thin cloud-only mode:** Safely prune local SQLite row blobs and catalog bodies after verified `rclone` backups (`tabularium thin-prune`), keeping lossless incremental deduplication and strict rebuild guards.
- **Built-in auto-updater:** `tabularium update --check`, `tabularium update --yes`, and optional daily scheduled updates (`tabularium update --enable-auto`).

## Architecture

```
Local Agent Sessions (T3 Code / Claude Code / Codex / OpenCode / Gemini)
        │
        ▼  [1. Secret Scrubbing at Ingest]
tabularium run  ──► data/db/*.sqlite + data/catalog.sqlite + data/sync/chunks/*.jsonl.zst
        │
        ├──► Local Mode: tabularium serve reads data/sync/chunks/ directly
        └──► Remote Mode: rclone sync/offload ──► VPS / Docker tabularium-server
                                                        │
                                                        ▼  [2. Defense-in-depth Redaction]
                                            USearch HNSW (512d) + SQLite FTS5 + Intelligence
                                                        │
                                                        ▼  [3. Bearer Token Auth]
                                            tabularium-mcp (7 MCP tools) / HTTP API / CLI
```

## Quick Start (Local, 3 Commands)

Requires Python 3.11–3.14 (macOS or Linux).

```bash
git clone https://github.com/Deikus-LXXVII/tabularium.git
cd tabularium
./install.sh --server --with-token
```

Then run your first archive snapshot and start the local memory server:

```bash
tabularium run
tabularium serve
```

Verify everything in one JSON call:

```bash
tabularium doctor
```

Print a ready-to-paste MCP configuration for your coding agent:

```bash
tabularium setup-mcp --client generic   # or --client claude | --client codex
```

For automated setup by an AI coding agent, point the agent at [AGENT_SETUP.md](AGENT_SETUP.md).

## Remote Server & Docker Deploy

### Docker Compose

```bash
export TABULARIUM_TOKEN="$(python3 -c 'import secrets; print(secrets.token_urlsafe(32))')"
docker compose up -d
```

### Systemd (Linux VPS)

1. Install into `/opt/tabularium/.venv` with `pip install ".[server]"`.
2. Write `TABULARIUM_TOKEN=<random-secret>` into `/etc/tabularium/env` (`chmod 600`).
3. Copy `deploy/tabularium-server.service`, `deploy/tabularium-audit.service`, and `deploy/tabularium-audit.timer` to `/etc/systemd/system/`.
4. Run `systemctl daemon-reload && systemctl enable --now tabularium-server.service tabularium-audit.timer`.

Non-loopback binds refuse to start without `TABULARIUM_TOKEN` (unless `TABULARIUM_ALLOW_UNAUTH_REMOTE=1` is explicitly set). On macOS, `tabularium` automatically reads `tabularium-token` from macOS Keychain and only sends Bearer headers to loopback, Tailscale (`100.64.0.0/10`), or HTTPS URLs.

## Background Schedule & Auto-Update

```bash
# Archive every 10 minutes (launchd on macOS, systemd user timer on Linux)
tabularium install

# Thin cloud-only mode (requires TABULARIUM_REMOTE configured in rclone)
tabularium install --remote gdrive:tabularium --thin

# Check or apply updates from GitHub Releases
tabularium update --check
tabularium update --yes --extras server

# Enable/disable daily automatic updates
tabularium update --enable-auto
tabularium update --disable-auto
```

## Key CLI Commands

| Command | Purpose |
|---|---|
| `tabularium init [--with-token]` | Initialize data directory, generate token, print MCP snippet |
| `tabularium doctor` | Full JSON health, dependency, and source check |
| `tabularium setup-mcp --client ...` | Print MCP configuration for generic/Claude/Codex clients |
| `tabularium run` | Archive sessions (secret-scrubbed) and export new chunks |
| `tabularium serve` | Run the hybrid vector + FTS5 HTTP memory server |
| `tabularium memory "query"` | Hybrid semantic + FTS5 search (`--mode hybrid\|vector\|fts`) |
| `tabularium distilled ["query"]` | Search distilled thread cards or list project passports |
| `tabularium errors "HTTP 429"` | Search extracted `(error -> candidate fix)` pairs |
| `tabularium benchmark --days 30` | Model and project reliability telemetry |
| `tabularium audit --days 7` | Compliance and recurring-failure report |
| `tabularium thin-prune [--dry-run]` | Shrink local SQLite blobs after verified remote offload |
| `tabularium scan-secrets <path>` | Scan files for unredacted secrets (exit 1 on hits) |
| `tabularium update [--check\|--yes]` | Check or apply GitHub Release updates |

## License

MIT — see [LICENSE](LICENSE).
