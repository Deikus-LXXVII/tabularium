# Changelog

## Unreleased

- Read Fornax experiment cards with `schema: 2` (experiment, parent, project, thread, script and dataset digests, accelerator, precision, micro batch, VRAM expected and observed, GPU utilisation, steps, duration, estimated CU and its basis, outcome, artifact status). Records without `schema` still index as before. `colab_experiment` chunks of `schema: 2` records use `job_id` as their id, so retries that reuse an `experiment_id` keep separate chunks. Records without `schema` keep their old id, so re-ingest creates no duplicates.
- Classified `session_lost` runs as infrastructure failures. The error-fix index gained a `category` column (`code` or `infrastructure`) and `/errors/search` returns it; compact output shows it only when it is not `code`. The upgrade backfills failed and `session_lost` experiment runs into the error index once, in one transaction, keyed by its own marker. It does not reset the distillation watermark. A `stopped` run is not an error.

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
