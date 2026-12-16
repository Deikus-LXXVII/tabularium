# Changelog

## Unreleased

- Added the `memory_resume` MCP tool and the `/resume` endpoint. One call returns decisions, completed work, open items, failed approaches, changed files and active threads since a checkpoint (`since_seq`, default: the last 48 h of project activity). Each item carries an evidence level: `owner_stated`, `agent_reported` or `verified_by_check`. A completed claim is `verified_by_check` only when the last check command of its turn passed, no check in that turn failed, and the shared check oracle (the same one that decides `verified` error fixes) accepts the run. The oracle is allowlist-based: it proves a pass only for one plain check command (`[cd <dir> &&] [VAR=val ...] <check tool> <args>`, optionally with `nice`, `ionice` and output redirects). Anything else (`;`, `||`, pipes, subshells, `bash -c`, `env`, `timeout`, heredocs, control flow, `set`) is unproven, never a pass. A pass also needs exit status `completed`, no failure, crash, timeout or non-zero exit marker, untruncated output, and a complete success summary: `cargo test` result lines that match their `running N tests` headers, a final `Finished` for `cargo build`, `check` and `clippy`, the pytest `N passed` line, `ok` lines for `go test`, or the `Command exited with code 0.` header the archive stores for every other tool. Commands that never run tests (`--no-run`, `--list`, `--collect-only`, `--fixtures`, `--listTests`, `--version`, `--help`, `cargo nextest list`, `go test -list` and `-c`) are not checks. When several projects match, every item and thread carries its `project`. Rows without a thread id never vouch for each other. `next_seq` resumes incrementally and never passes the last scanned row. A cursor beyond the project's newest seq resets to the default window with `cursor_reset: true`. The response carries the store `generation`. `max_bytes` is a hard cap on the wire (compact JSON); `next_seq`, `since_seq`, `project` and `truncated` are always kept and `omitted` is recomputed after capping.
- Added resolution tracking for error fixes. Each fix carries `resolution`: `suggested` (an error and a later fix text exist), `attempted` (files changed after the error), `verified` (the same check passed after the edit) or `regressed` (the error came back after a verified pass). `memory_error_fix` accepts `min_resolution` to hide weaker or regressed fixes, results rank `verified` first, and `memory_brief` reports each fix's resolution. Ingesting tombstones for deleted threads recomputes the affected pairs from the remaining chunks. A fix is `verified` only when the check oracle proves the same check (same command, directory and environment) passed after an edit that did not add a test skip. The oracle is allowlist-based and prefers precision to recall: a check line it cannot prove (a pipe, `||`, a shell wrapper, truncated output, a missing exit code) leaves the fix `attempted`.
- `memory_brief` no longer falls back to other projects silently. The new `scope` input (`project`, `global`, `project_then_global`) defaults to `project` when a project is given. `project` matches exactly (case-insensitive) first and falls back to a substring only when no exact project exists; `matched_projects` lists what matched. A widened result carries `scope_widened: true`. A reply from a server without scope support carries `scope_unverified: true`. Every compact hit, card and error fix carries `project`. `query` is optional when `project` is given.
- `memory_thread` accepts `tail` (last chunks) and `around_seq` (window around a chunk seq; the nearest row when the seq is outside the thread). Compact thread chunks now include `seq`.
- `max_bytes` on `memory_brief` is a hard cap: items are dropped and `truncated: true` is set.
- Read Fornax experiment cards with `schema: 2` (experiment, parent, project, thread, script and dataset digests, accelerator, precision, micro batch, VRAM expected and observed, GPU utilisation, steps, duration, estimated CU and its basis, outcome, artifact status). Records without `schema` still index as before. `colab_experiment` chunks of `schema: 2` records use `job_id` as their id, so retries that reuse an `experiment_id` keep separate chunks. Records without `schema` keep their old id, so re-ingest creates no duplicates.
- Classified `session_lost` runs as infrastructure failures. The error-fix index gained a `category` column (`code` or `infrastructure`) and `/errors/search` returns it; compact output shows it only when it is not `code`. The upgrade backfills failed and `session_lost` experiment runs into the error index once, in one transaction, keyed by its own marker. It does not reset the distillation watermark. A `stopped` run is not an error.
- Stored the Annona `route_id` on `subagents` and delegation `actions` from an explicit `Route: <rt_id> role=<role> task_kind=<kind>` header in the marker block at the top of a brief (at most 3 consecutive marker lines from line 1, ended by the first blank or non-marker line; leading whitespace disqualifies a line). The role must belong to Annona's role enum, otherwise it is `unknown`.
- Classified every delegated task as `accepted`, `rework_required`, `rejected`, `infrastructure_failure` or `unknown` (`delegations` table, `delegation_outcome` chunks). Rework needs a `Rework-of: <rt_id>` header in a later brief; rejection needs a `Discarding <rt_id>` or `Rejected <rt_id>:` line at the top of a parent message (first non-empty line, at most 5 consecutive such lines; nothing lower in a message counts).
- Recomputed delegation outcomes on every sync while their source messages exist, and froze only tasks whose sources a thin prune removed, so a thin prune can no longer turn rejected or rework tasks into accepted ones. Thin prune now stamps `thin_pruned_at` with nanosecond precision, and a whole-second stamp counts as the end of that second. Markers are read positionally, without markdown parsing, and timestamps compare as precise instants.
- Took a delegated-task thread's completion time from its latest run (by ordinal, or by start time when ordinals are missing or tied), and left it unknown when that run did not complete or has no `completed_at`.
- Kept `delegation_outcome` chunks out of `/analytics/models`, the weekly audit, thread distillation, `GET /thread` (all window modes), `memory_resume` (its claims, threads, project window and `next_seq`) and the error-fix and experiment-failure indexes. They stay searchable through `/search` with a low rank.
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
