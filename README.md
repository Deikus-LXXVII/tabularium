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
| `memory_routing_outcomes` | How delegated work turned out per role, provider and model (aggregates only) |
| `memory_audit` | Compliance and recurring-failure audit |
| `memory_status` | Server health and index counters |

A fix is `suggested` when only text proposed it, `attempted` once a completed file edit or one plain configuration command followed, and `verified` only with proof: the same check (program, normalized arguments and working directory, compared exactly) that failed later completed with exit status visible to the shell, in the same attempt, after an edit, with no failure marker in its output and no test skip added in between. Only one plain check command counts: an optional leading `cd <relative dir> &&`, then the allowed environment (`RUST_BACKTRACE`, `RUST_LOG`, `CARGO_TERM_COLOR`, `NO_COLOR`, `PYTHONDONTWRITEBYTECODE`, `CARGO_TARGET_DIR`, `CARGO_INCREMENTAL`, `CARGO_BUILD_JOBS`, which stay outside the identity), optional `nice` and `ionice`, and a known check tool with allowlisted flags. Nothing counts as a pass when the command line is anything else: a pipe, a redirect, `;`, `||`, `&&` after anything but that `cd`, a trailing `&`, `set`, a subshell or a shell wrapper; when the status is not exactly `completed`; when arguments or any other environment variable skip or narrow tests (`--skip`, `--exclude`, `--ignored`, `-k 'not …'`, `PYTEST_ADDOPTS`); or when the command, its input or its output carries a truncation marker. A check name inside a quoted argument (`git commit -m "fix; cargo test"`) is not a check run. Archived input that starts with `{` is read as a command only when it is a complete JSON object with exactly one of `command` or `cmd`, and that value is a string or an array of strings. Every other key must be on a list of inert keys (`description`, `timeout`, `timeout_ms`, `run_in_background`, `dangerouslyDisableSandbox`, `with_escalated_permissions`, `sandbox_permissions`, `justification`, `prefix_rule`, `yield_time_ms`, `max_output_tokens`, `login`, `tty`, an empty `env`, and the directory keys `workdir`, `cwd` and `working_dir`). A key outside that list (`args`, `environment`, `workingDirectory`, `shell` …) makes the command not plain. Cut JSON (read as plain text: not a check, or unproven when the check name is outside quotes), an object with both keys, a value of any other type, non-string array items, an unknown key and directory keys that resolve to different places are never a pass and never a failure. An archived chunk whose text holds more than one `\nOutput: ` has no certain boundary between input and output: its whole text is read as the command, so it is never a pass and never a failure. A single `\nOutput: ` inside the input of a command that printed nothing is not a real boundary either, because the archive leaves the `Output:` section out when the output is empty. For that reason both blocking scans, the test-skip scan and the `memory_resume` mention gate, always read the whole chunk text (input and output together, not the parsed command). The one exemption of the skip scan is a chunk whose parsed command is one plain check and that holds either exactly one `\nOutput: ` with non-empty output after it, or no output marker and no newline in the input. A non-empty `env` object stays in the command text as unresolved context, so the block scans see its contents, and the command is never a pass.

Each decision uses a strict rule where it grants and a loose rule where it blocks, so a parsing gap can only cost recall. Granting is an allowlist: a pass needs one plain check command (above), and an edit that advances a fix to `attempted` from a shell command needs one simple command line, an optional leading `cd <relative dir> &&` (no `..`, not absolute) and then one known mutating command with the arguments it needs. No flag is allowed, with two exceptions: `sed -i` (exactly `-i`, at most an empty `''` suffix) followed by one `s/…/…/[gI]` or `/…/d` script and files, and `chmod` with a mode such as `+x`, `u+x` or `644`. Every other argument must be a clean relative path or package name: no leading `/` or `-`, no `..` segment, no `=`, only letters, digits and `._/@:+,-`. The commands are `sed -i <script> <file>`, `git apply|restore|revert <name>`, `patch <name>`, `cargo add|remove <crate>` or `cargo update`, `npm|pnpm|yarn|bun install|i` or `add|remove <package>`, `pip install <package>`, `pip3 install <package>`, `uv add|remove <package>` or `uv pip install <package>`, `brew install <formula>`, `rustup update`, `rustup default <toolchain>`, `rustup override set <toolchain>`, `rustup override unset`, `rustup toolchain install|uninstall <toolchain>`, `chmod <mode> <file>`, `launchctl load|unload|bootout|kickstart|enable|disable <name>`, `launchctl bootstrap <domain> <name>` and `systemctl restart|reload|enable <unit>`. A flagged form such as `npm install -v`, `cargo add --dry-run serde`, `pip install -r requirements.txt` or `patch -p1 -i fix.patch` advances nothing, and neither does an absolute or `..` path. Words are bare or single-quoted; a `;`, `&`, `|`, `>`, `<`, `$`, backtick, parenthesis, double quote, heredoc, environment prefix, `sudo` or `bash -c` means no grant. Blocking is an over-approximation: any text that matches a test-skip pattern in the chunk of a shell command, whatever its status or shape, blocks `verified`; the only exemption is a chunk that is one plain check command (above). The patterns include `#[ignore]` (also `# [ignore]` and a backslash-escaped `# \[ignore\]`), `#[cfg_attr(…, ignore)]`, `pytest.mark.skip`, `skipif` and `xfail` (with or without `@`), `pytest.skip(`, `pytest.xfail(`, `unittest.skip`, `skipTest(`, `expectedFailure`, `--deselect`, `.skip(` and `-k` followed anywhere on the line by `not`. A diff is matched over its joined added lines, so a rustfmt-split `#[cfg_attr(` … `ignore` … `)]` counts. A sed script, a patch that removes a skip, a runner option (`cargo test --config`, `go test -exec`) and `cargo test -- --skip slow` all block, and so does a command that only removes or searches for a skip (`sed -i '/#[ignore]/d'`, `grep -rn '#\[ignore\]' src`). A `memory_resume` completed claim is `verified_by_check` only when at least one later command of the turn names a check tool and every command that does is one plain check command that passed. The gate reads the whole text of every command chunk of the turn, including a chunk whose command cannot be parsed (an empty input with only a title), and any later command of the turn that matches a test-skip pattern keeps the claim `agent_reported`. A command names a check tool by words. Line continuations, `\n`/`\t`/`\r` escapes, quotes, `$` and backslashes are removed first, then the lowercase text is split on every character that is not an ASCII letter or digit. In the command part of the chunk (everything before the first `\nOutput: `), a mention is the word `pytest`, `tsc`, `mypy`, `ruff`, `jest`, `vitest`, `nextest`, `unittest`, `tox`, `nox` or `cargo`, `py` followed by `test`, `make` followed anywhere later by `test` or `check`, `go` (or `go1`, `go122` …) followed later by `test`, `vet` or `build`, or `npm`, `pnpm`, `yarn` or `bun` followed later by `t`, `tst`, `test` or `check`. In the rest of the chunk (the output, or input text after a fake boundary), `cargo` needs a later `test`, `build`, `check`, `clippy`, `nextest` or `fmt`, and the package managers need `tst`, `test` or `check`, so a `git status` or `ls` that lists `Cargo.toml` does not block. Flag order, line continuations, `$''` splices and `.exe` or version suffixes cannot hide a name, and a harmless command that names a tool (`cargo add serde`, `echo ruff is fast`) counts as a mention. Status and truncation do not matter for this gate, so `'cargo' 'test'`, `cargo -q --locked test`, `bash -c 'cargo test'`, `{"command":123,"cmd":["cargo","test"]}` and a commit message that says `cargo test` keep the claim `agent_reported`. A check is reported as failed, and as `check still failing`, only when the line is one plain check command. An attempt ends at the next recurrence of the same error signature, so a wrong first attempt never lends its fix text or its later pass to the right one. A fix becomes `regressed` when a specific error signature reappears after verification, in the same thread or in the same project from the same check; verification time unknown or generic signatures never regress a fix. Results rank verified, attempted, suggested, then regressed (shown with a `warning`). Each record carries `evidence` (`check_command`, `check_scope`, `same_check_passed`, `error_recurred`, `changed_files`), `confidence` and an opaque `source_ref`. A server that predates resolution labels makes `min_resolution` fail with `server_unsupported_min_resolution` instead of returning unfiltered rows. Deleting source chunks also recomputes or removes the cards and pairs derived from them.

### Known limits of the check oracle

These constructed bypasses remain by design, because closing them would need a full shell parser and this oracle prefers a documented gap to a parser it cannot prove correct.
- Shell-quote splicing of a skip token (`echo '#''[ignore]'`) hides the token from the skip scan.
- Escape-encoded tool names (`$'py\x74est'`, or `pytest` written as a JSON `\u0070ytest` escape in the input) hide the name from the mention gate.
- A chunk of a command that printed nothing can collide with its own summary line, so a pass or a failure may be read from text that was not output.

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
| `/analytics/routing` | GET | `?since_days=30&project=` |
| `/audit` | GET | `?days=&compact=1` |
| `/sync`, `/intelligence/refresh` | POST | Trigger ingest or re-distillation |

Security: Bearer token (constant-time compare) from `TABULARIUM_TOKEN`, `server.env` or the macOS Keychain; `Host` header check; cross-origin POSTs are rejected unless listed in `TABULARIUM_ALLOWED_ORIGINS`. The server refuses non-loopback binds without a token unless `TABULARIUM_ALLOW_UNAUTH_REMOTE=1`.

Speed: a 256-entry query-embedding LRU and a 128-entry search-result LRU (60 s TTL, cleared whenever new chunks are ingested) serve repeat queries in a few milliseconds. Search requests take inference priority over background embedding.

### Delegation outcomes

Every archive pass classifies each delegated task (a `subagents` row or a `thread:delegated-task:*` thread with a parent) and stores one `delegations` row plus one `delegation_outcome` chunk with no prompt text. These chunks are excluded from `/analytics/models`, the weekly audit, thread distillation, `GET /thread`, `memory_resume` and the error-fix and experiment-failure indexes. They stay searchable through `/search` with a low rank.

A task owns a route id only through the marker block at the very top of its brief: the consecutive lines from line 1, at most 3, that are marker lines. The block ends at the first blank line or the first line that is not a marker line. A line with leading whitespace is not a marker line. The route header is:

```
Route: <rt_id> role=<annona-role> task_kind=<kind>
```

`<rt_id>` is `rt_` plus 26 lowercase letters or digits. `role` must be one of `feature`, `refactoring`, `bug-fix`, `perf-issue`, `hillclimb`, `judgment`, `strongest-judgment`, `thermos`, `no-comments`, `swarm`, `arena`, `interrogate`, `review`, `research`, `general`; anything else is stored as `unknown`. `task_kind` is stored only when it is one token of `[a-z0-9_-]` up to 40 characters. Nothing below the marker block counts: route ids, code fences, `<task-notification>` text and marker-looking lines anywhere else in a brief are ignored, and a brief whose line 1 is not a marker line has no markers.

A brief marks an earlier task for rework with `Rework-of: <rt_id>` inside the marker block, or with `Fix for <rt_id>` or `Re-check of <rt_id>` as line 1 only.

A parent message (human or assistant) rejects a task only through its first non-empty line, which must start exactly with `Discarding <rt_id>` or `Rejected <rt_id>:`. Up to 5 consecutive such lines at the top of the message count, so one message can reject several ids. The block ends at the first blank line or the first line that is not a rejection line. Nothing further down a message counts. Messages that start with `<task-notification>` or `Delegated task` never reject. The parent agent therefore writes every rejection as the first line of its message.

| Outcome | Rule |
|---|---|
| `infrastructure_failure` | The task ended in a failed or timed-out state and produced no assistant output, or its error text names auth, quota, rate limit, timeout or a failed start |
| `rejected` | The top block of a parent message holds a `Discarding <rt_id>` or `Rejected <rt_id>:` line for the task's route id |
| `rework_required` | A later task in the same parent thread carries `Rework-of: <rt_id>` (or the line-1 aliases) in its marker block for the task's route id |
| `accepted` | Route header present, completed, `completed_at` known and at least one hour old, no rework or rejection marker |
| `unknown` | Everything else, including fresh completions and tasks without a route header |

Order of precedence: infrastructure failure, rejected, rework, accepted. While a task's source messages and actions still exist, every sync recomputes its outcome, so a later `Rework-of` or rejection can change an earlier outcome. After a thin prune, a task that started at or before the prune instant (a whole-second stamp counts as the end of that second) keeps its stored outcome, and a task without one stays `unknown`. A delegated-task thread without a `subagents` row takes its completion time from its latest run (by ordinal, or by start time when ordinals are missing or tied), and only when that run completed and carries a `completed_at`; otherwise the completion time is unknown. Titles, shared worktrees and ids cited in review briefs never count. `GET /analytics/routing?since_days=30` and `memory_routing_outcomes` return `{role, provider, model, n, accepted, rework_required, rejected, infrastructure_failure, unknown, median_duration_sec}` groups. The aggregate carries no prompt text and no project name unless the `project` parameter filters on one.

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
