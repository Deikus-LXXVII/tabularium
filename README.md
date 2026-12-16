# Tabularium

Tabularium archives the sessions of your AI coding agents, scrubs secrets before anything touches disk, and gives every agent a searchable long-term memory over MCP.

Version 1.0.0 is a single Rust binary. One file installs the archiver, the CLI, the stdio MCP client and, when built with `--features server`, the hybrid vector + FTS5 memory server.

## What it does

- **Archives every agent session** from T3 Code, Claude Code, Codex, OpenCode, Grok, Gemini/Antigravity and Fornax Colab experiments into an immutable, deduplicated store.
- **Scrubs secrets at ingest.** Provider keys (`sk-*`, `ghp_*`, `github_pat_*`, `hf_*`, `AKIA*`/`ASIA*`, `ya29.*`, JWTs, Slack, Stripe and more), `Bearer` headers, private keys, URL passwords, CLI password flags and nested JSON fields up to depth four are redacted in files, SQLite rows, chunk exports and again on the server. Files of any size stream through the redactor, including extensionless files and invalid UTF-8.
- **Stores efficiently.** Aged files are packed with zstd level 3. Large versions become `TBDELTA1` prefix deltas against a keyframe (legacy `MADELTA1` deltas still read). Every pack and delta is read back and SHA-1 checked before the original is removed.
- **Event-driven.** `tabularium watch` reacts to file-system events with a 180 s debounce and runs a safety sweep every 6 hours. An idle machine causes zero wakeups.
- **Hybrid memory server.** EmbeddingGemma 300M (ONNX, int8, 512-dim Matryoshka) + USearch HNSW + SQLite FTS5 with reciprocal-rank fusion, distilled thread cards with failed approaches, an error-to-fix index, model analytics and a weekly compliance audit.
- **Thin MCP client.** `tabularium-mcp` holds no database and no model. It asks the server for compact payloads, so upgrading the server upgrades ranking, deduplication and formatting for every open agent session without restarting it.

## Install

Prebuilt binaries ship for macOS (Apple Silicon) and Linux x86_64. The Linux build includes the memory server.

```bash
curl -fsSL https://raw.githubusercontent.com/Deikus-LXXVII/tabularium/main/install.sh | bash
```

From a checkout (uses `cargo` when present):

```bash
git clone https://github.com/Deikus-LXXVII/tabularium.git
cd tabularium
./install.sh                    # client: archiver + CLI + MCP
./install.sh --server           # also builds the memory server (ONNX Runtime + USearch)
```

The installer puts `tabularium` in `~/.local/bin` and links `tabularium-mcp`, `tabularium-server` and `tabularium-audit` to it. The binary picks its role from the name it is started with.

## Quick start

```bash
tabularium init            # create the data directory, print an MCP snippet
tabularium run             # first archive pass
tabularium install         # background watcher (launchd on macOS, systemd user unit on Linux)
tabularium doctor          # JSON health report
```

Point your agent at the MCP client:

```bash
tabularium setup-mcp --client claude     # or generic | codex
```

## MCP tools

| Tool | Purpose |
|---|---|
| `memory_brief` | One call, about 1 KB: top distilled cards with failed approaches, top error fixes, top message hits, hot files. `scope` keeps hits inside the project unless widening is asked for |
| `memory_resume` | What happened in a project since a checkpoint: decisions, completed, open, failed approaches, changed files, threads, each with an evidence level |
| `memory_search` | Hybrid vector + FTS5 search (`messages_only=true` for conclusions, `mode="fts"` for exact symbols) |
| `memory_thread` | Chronological chunks of one thread (`tail`, `around_seq` for windows) |
| `memory_distilled` | Distilled thread cards, or project passports when called without a query |
| `memory_error_fix` | Past error → fix pairs, each tagged `suggested`, `attempted`, `verified` or `regressed` with evidence and confidence; `min_resolution` hides weaker fixes |
| `memory_analytics` | Model and project reliability telemetry |
| `memory_audit` | Compliance and recurring-failure audit |
| `memory_status` | Server health and index counters |

A fix is `suggested` when only text proposed it, `attempted` once a completed file edit or configuration command followed, and `verified` only with proof: the same check (program, relative arguments, working directory and semantic environment, compared exactly) that failed later completed with exit status visible to the shell, in the same attempt, after an edit, with no failure marker in its output and no test skip added in between. Nothing counts as a pass when the command line hides the exit status (`|| true`, `; true`, a trailing `&`, a pipe without `set -o pipefail`), when the status is not exactly `completed`, when arguments or environment skip or narrow tests (`--skip`, `--exclude`, `--ignored`, `-k 'not …'`, `PYTEST_ADDOPTS`), or when the output is truncated without a success marker. An attempt ends at the next recurrence of the same error signature, so a wrong first attempt never lends its fix text or its later pass to the right one. A fix becomes `regressed` when a specific error signature reappears after verification, in the same thread or in the same project from the same check; verification time unknown or generic signatures never regress a fix. Results rank verified, attempted, suggested, then regressed (shown with a `warning`). Each record carries `evidence` (`check_command`, `check_scope`, `same_check_passed`, `error_recurred`, `changed_files`), `confidence` and an opaque `source_ref`. A server that predates resolution labels makes `min_resolution` fail with `server_unsupported_min_resolution` instead of returning unfiltered rows. Deleting source chunks also recomputes or removes the cards and pairs derived from them.

All tools return compact JSON by default. Pass `verbose=true` for the full server payload. Against servers older than 1.0.0 the client compacts locally and assembles `memory_brief` from three calls.

## Memory server

```bash
cargo build --release --features server
TABULARIUM_TOKEN="$(openssl rand -base64 32)" TABULARIUM_HOST=127.0.0.1 tabularium serve
```

The server reads `memory.sqlite`, `vectors.usearch` and `models/direct-onnx/<repo>/onnx/model_quantized.onnx` from `TABULARIUM_SERVER_DATA_DIR`, so an existing 0.x data directory is picked up as is. Missing model files download from Hugging Face on first use.

| Endpoint | Method | Notes |
|---|---|---|
| `/health` | GET | No auth |
| `/search` | POST | `{query, mode, limit, messages_only, project, model, provider, kind, tool_name, thread_id, since, until, compact, max_chars}` |
| `/brief` | POST | `{project, query, scope, max_bytes, verbose}` |
| `/resume` | POST | `{project, since_seq, thread_id, limit, max_bytes}` |
| `/distilled/search` | POST | `{query, project, since, limit, compact}` |
| `/errors/search` | POST | `{query, project, limit, compact, max_chars, min_resolution}` |
| `/projects`, `/distilled/projects` | GET | `?compact=1` |
| `/thread/{id}` | GET | `?limit=&messages_only=1&compact=1&max_chars=&tail=1&around_seq=` |
| `/analytics/models` | GET | `?days=&compact=1` |
| `/audit` | GET | `?days=&compact=1` |
| `/sync`, `/intelligence/refresh` | POST | Trigger ingest or re-distillation |

Security: Bearer token (constant-time compare) from `TABULARIUM_TOKEN`, `server.env` or the macOS Keychain; `Host` header check; cross-origin POSTs are rejected unless listed in `TABULARIUM_ALLOWED_ORIGINS`. The server refuses non-loopback binds without a token unless `TABULARIUM_ALLOW_UNAUTH_REMOTE=1`.

Speed: a 256-entry query-embedding LRU and a 128-entry search-result LRU (60 s TTL, cleared whenever new chunks are ingested) serve repeat queries in a few milliseconds. Search requests take inference priority over background embedding.

### systemd

Copy `deploy/*.service` and `deploy/*.timer` to `/etc/systemd/system/`, put `TABULARIUM_TOKEN=...` in `/etc/tabularium/env` (`chmod 600`) and run `systemctl enable --now tabularium-server.service tabularium-audit.timer`.

### Docker

```bash
export TABULARIUM_TOKEN="$(openssl rand -base64 32)"
docker compose up -d
```

## CLI

| Command | Purpose |
|---|---|
| `tabularium run` / `watch` | One archive pass / event-driven archiver |
| `tabularium status`, `index`, `threads`, `show`, `search` | Local archive and catalog |
| `tabularium memory`, `distilled`, `errors`, `brief`, `benchmark`, `audit` | Queries against the memory server |
| `tabularium sync`, `offload`, `backfill-db-sync`, `thin-prune`, `sync-plan` | rclone cloud copy and safe local pruning |
| `tabularium pack`, `verify` | zstd packing and integrity checks |
| `tabularium scan-secrets <path>` | Exit 1 when unredacted secrets are found |
| `tabularium install`, `uninstall`, `update` | Background service and self-update from GitHub Releases |

## Configuration

| Variable | Default | Meaning |
|---|---|---|
| `TABULARIUM_DATA_DIR` | `~/.local/share/tabularium` | Archive root |
| `TABULARIUM_SERVER_URL` | `http://127.0.0.1:8742` | Memory server used by CLI and MCP |
| `TABULARIUM_REMOTE` | empty | rclone remote for `sync` / thin mode |
| `TABULARIUM_THIN_MODE` | `0` | Offload and prune after each run |
| `TABULARIUM_DEBOUNCE_SEC` | `180` | Watcher debounce |
| `TABULARIUM_FSYNC` | `0` | fsync redacted file copies |
| `TABULARIUM_REDACT_EXTRA_PATTERNS` | empty | Extra regexes, one per line |
| `TABULARIUM_TRUSTED_HOSTS` | empty | HTTPS hosts that may receive the token |
| `TABULARIUM_LOG_FILE` | `~/Library/Logs/tabularium.log` on macOS | Rotated at 5 MB |

## Development

```bash
CARGO_BUILD_JOBS=3 cargo test
CARGO_BUILD_JOBS=3 cargo clippy --all-targets -- -D warnings
CARGO_BUILD_JOBS=3 cargo test --features server
```

## License

MIT, see [LICENSE](LICENSE).
