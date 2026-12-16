# Changelog

## Unreleased

- Stored the Annona `route_id` on `subagents` and delegation `actions` from an explicit `Route: <rt_id> role=<role> task_kind=<kind>` header in the marker block at the top of a brief (at most 3 consecutive marker lines from line 1, ended by the first blank or non-marker line; leading whitespace disqualifies a line). The role must belong to Annona's role enum, otherwise it is `unknown`.
- Classified every delegated task as `accepted`, `rework_required`, `rejected`, `infrastructure_failure` or `unknown` (`delegations` table, `delegation_outcome` chunks). Rework needs a `Rework-of: <rt_id>` header in a later brief; rejection needs a `Discarding <rt_id>` or `Rejected <rt_id>:` line at the top of a parent message (first non-empty line, at most 5 consecutive such lines; nothing lower in a message counts).
- Recomputed delegation outcomes on every sync while their source messages exist, and froze only tasks whose sources a thin prune removed, so a thin prune can no longer turn rejected or rework tasks into accepted ones. Thin prune now stamps `thin_pruned_at` with nanosecond precision, and a whole-second stamp counts as the end of that second. Markers are read positionally, without markdown parsing, and timestamps compare as precise instants.
- Took a delegated-task thread's completion time from its latest run by ordinal, and left it unknown when that run did not complete or has no `completed_at`.
- Kept `delegation_outcome` chunks out of `/analytics/models`, the weekly audit, thread distillation and `GET /thread`.
- Bounded the `Act as the <role> sub-agent` and `Use the <skill> skill` heuristics to short identifiers so a prompt without the terminator no longer leaks into the role.
- Added `GET /analytics/routing` and the `memory_routing_outcomes` MCP tool: per role, provider and model outcome counts with median duration.

## 1.0.0

- Rewrote Tabularium as one Rust binary. `tabularium-mcp`, `tabularium-server` and `tabularium-audit` are links to it.
- Kept the on-disk formats: `index.sqlite`, `db/*.sqlite`, `catalog.sqlite`, `memory.sqlite`, `vectors.usearch`, `TBDELTA1` / `MADELTA1` deltas and the JSONL sync segments. Redacted SQLite rows serialize byte-for-byte like 0.1.x, so existing archives keep deduplicating.
- Added `tabularium watch`: event-driven archiving with a 180 s debounce (`TABULARIUM_DEBOUNCE_SEC`) and a 6-hour safety sweep. `tabularium install` now installs the watcher by default (`--interval-mode` keeps the old schedule).
- Added the `memory_brief` MCP tool and the `/brief` endpoint: distilled cards with failed approaches, error fixes, message hits and hot files in about 1 KB.
- Added `failed_approaches` to distilled thread cards (`/distilled/search`, `/brief`). Existing servers re-distill once after the schema upgrade.
- Added server-side compact mode (`compact` on `/search`, `/distilled/search`, `/errors/search`, `/projects`, `/thread/{id}`, `/analytics/models`, `/audit`). The MCP client is a thin client and compacts locally only for older servers.
- Added a 256-entry query-embedding LRU and a 128-entry search-result LRU (60 s TTL, cleared on ingest).
- Added `/projects` as an alias of `/distilled/projects`, a cross-origin POST guard (`TABULARIUM_ALLOWED_ORIGINS`) and Keychain token lookup for the server.
- Indexed Fornax Colab experiment records (`~/.local/share/fornax/experiments`) as `colab_experiment` chunks; failed runs with a diagnosis or hint feed the error-fix index.
- Rotated the launchd log at 5 MB, added `release.yml` with prebuilt macOS aarch64 and Linux x86_64 (server) binaries and a checksum-verified self-updater.
- Removed the Python package.

## 0.1.2

- Accept legacy `MADELTA1` prefix-delta headers when reading and verifying migrated archives while writing `TBDELTA1` for new deltas.

## 0.1.1

- Skip `__pycache__`, `.git`, virtualenvs, bytecode, and binary files in `tabularium scan-secrets` to prevent false positives on compiled `.pyc` artifacts.

## 0.1.0

- Initial public MIT release of **Tabularium**.
- Ingest-time secret scrubbing across DB capture, text file archiving, chunk exports, and server ingestion.
- Multi-agent session archiver with zstd + delta compression.
- Hybrid vector (ONNX EmbeddingGemma 512d MRL INT8 + USearch HNSW) + SQLite FTS5 memory server supporting both local-directory and remote `rclone` modes.
- Distilled thread cards, project passports, extracted error-to-fix index, model/project benchmark telemetry, and weekly automated audit.
- 7-tool stdio MCP server, macOS Keychain / Bearer token auth, `init` / `doctor` / `setup-mcp`, Docker and systemd deploy templates, and a GitHub Releases self-updater.
