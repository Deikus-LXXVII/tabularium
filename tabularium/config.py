"""Default paths, agent source definitions, and environment configuration."""

import os
import re
from dataclasses import dataclass
from pathlib import Path

from tabularium.zstd_compat import ZstdError

HOME = Path.home()
DEFAULT_ROOT = Path(os.environ.get("XDG_DATA_HOME", HOME / ".local/share")) / "tabularium"
ROOT = Path(os.environ.get("TABULARIUM_DATA_DIR") or DEFAULT_ROOT).expanduser()
DEFAULT_REMOTE = os.environ.get("TABULARIUM_REMOTE", "").strip()
DEFAULT_MEMORY_URL = os.environ.get("TABULARIUM_SERVER_URL", "http://127.0.0.1:8742").strip()
REDACT_INGEST = os.environ.get("TABULARIUM_REDACT_INGEST", "1").strip().lower() not in ("0", "false", "no")
FSYNC_FILES = os.environ.get("TABULARIUM_FSYNC", "0").strip().lower() in ("1", "true", "yes")
KEYCHAIN_SERVICE = os.environ.get("TABULARIUM_KEYCHAIN_SERVICE", "tabularium-token")
LAUNCHD_LABEL = os.environ.get("TABULARIUM_LAUNCHD_LABEL", "io.tabularium.archive")
UPDATE_LABEL = os.environ.get("TABULARIUM_UPDATE_LABEL", "io.tabularium.update")

INTERVAL = 900
FULL_SCAN_EVERY = 24 * 3600
MARK_COLUMNS = ("updated_at", "time_updated")
CHUNK = 1 << 20
PACK_AFTER = 24 * 3600
PACK_VERSIONS_AFTER = 3600
PACK_EVERY = 3600
PACK_LEVEL = 3
PACK_MIN = 4096
SYNC_ZSTD_LEVEL = 3
UNREADABLE = (OSError, EOFError, ZstdError)
DELTA_MIN = 1 << 20
DELTA_MAX = 1 << 30
KEYFRAME_EVERY = 24
DELTA_SHARE = 0.5
DELTA_MAGIC = b"TBDELTA1"
SHA1_NAME = re.compile(r"[0-9a-f]{40}")

DEFAULT_SECRET_SKIPS = (
    ".env",
    ".env.*",
    "*.pem",
    "*.key",
    "*oauth*",
    "*token*",
    "*auth-state*",
    "*credential*",
    "*secret*",
    "*.db-shm",
    "*.lock",
)


@dataclass(frozen=True)
class FileSource:
    name: str
    root: Path
    skip: tuple[str, ...] = ()
    prune: tuple[str, ...] = ()
    only: tuple[str, ...] = ()


@dataclass(frozen=True)
class DbSource:
    name: str
    path: Path
    tables: tuple[str, ...]
    skip: tuple[str, ...] = ()
    marks: tuple[tuple[str, str], ...] = ()
    omit_columns: tuple[tuple[str, tuple[str, ...]], ...] = ()
    event_table: str | None = None
    event_driven_tables: tuple[str, ...] = ()
    active_threads_query: str | None = None


FILE_SOURCES: tuple[FileSource, ...] = (
    FileSource("claude", HOME / ".claude/projects", skip=DEFAULT_SECRET_SKIPS),
    FileSource("claude-file-history", HOME / ".claude/file-history", skip=DEFAULT_SECRET_SKIPS),
    FileSource("claude-plans", HOME / ".claude/plans", skip=DEFAULT_SECRET_SKIPS),
    FileSource("claude-tasks", HOME / ".claude/tasks", skip=DEFAULT_SECRET_SKIPS),
    FileSource("claude-paste-cache", HOME / ".claude/paste-cache", skip=DEFAULT_SECRET_SKIPS),
    FileSource("claude-uploads", HOME / ".claude/uploads", skip=DEFAULT_SECRET_SKIPS),
    FileSource("t3code-provider-logs", HOME / ".t3/userdata/logs/provider", skip=DEFAULT_SECRET_SKIPS),
    FileSource("t3code-attachments", HOME / ".t3/userdata/attachments", skip=DEFAULT_SECRET_SKIPS),
    FileSource("t3code-terminals", HOME / ".t3/userdata/logs/terminals", skip=DEFAULT_SECRET_SKIPS),
    FileSource("t3code-browser-artifacts", HOME / ".t3/userdata/browser-artifacts", skip=DEFAULT_SECRET_SKIPS),
    FileSource(
        "t3code-metadata",
        HOME / ".t3/userdata",
        only=("model-manifest.json", "usage-summary-cache-v1.json", "usage-model-rates.json"),
        prune=("*",),
    ),
    FileSource(
        "t3code-antigravity",
        HOME / ".t3/userdata/providers/antigravity",
        skip=DEFAULT_SECRET_SKIPS,
        prune=("scratch", "bin", "builtin", "cache", "crashes", "updater"),
    ),
    FileSource("opencode-tool-output", HOME / ".local/share/opencode/tool-output", skip=DEFAULT_SECRET_SKIPS),
    FileSource("opencode-shell", HOME / ".local/share/opencode/shell", skip=DEFAULT_SECRET_SKIPS),
    FileSource("grok", HOME / ".grok/sessions", skip=(*DEFAULT_SECRET_SKIPS, "*.sqlite", "*.sqlite-*")),
    FileSource("grok-memory", HOME / ".grok/memory-v2", skip=(*DEFAULT_SECRET_SKIPS, "*.sqlite", "*.sqlite-*")),
    *(
        FileSource(
            f"gemini-{directory}",
            HOME / ".gemini" / directory,
            skip=DEFAULT_SECRET_SKIPS,
            prune=("scratch", ".scratch", "bin", "builtin", "cache", "crashes", "updater"),
        )
        for directory in ("antigravity", "antigravity-cli", "antigravity-ide")
    ),
    FileSource("codex-sessions", HOME / ".codex/sessions", skip=DEFAULT_SECRET_SKIPS),
    FileSource("codex-archived-sessions", HOME / ".codex/archived_sessions", skip=DEFAULT_SECRET_SKIPS),
    FileSource("codex-index", HOME / ".codex", only=("session_index.jsonl", "history.jsonl"), prune=("*",)),
)

DB_SOURCES: tuple[DbSource, ...] = (
    DbSource(
        "t3code",
        HOME / ".t3/userdata/statev2.sqlite",
        tables=(
            "orchestration_v2_projection_*",
            "projection_*",
            "orchestration_v2_events",
            "orchestration_events",
            "orchestration_v2_thread_launch_workflows",
            "orchestration_command_receipts",
            "orchestration_v2_command_receipts",
            "orchestration_v2_effect_outbox",
            "orchestration_v2_turn_item_positions",
            "scheduled_tasks",
            "agent_feedback",
            "mcp_app_model_context",
            "pull_request_review_guides",
            "pull_request_files_viewed",
            "provider_session_runtime",
            "task_folders",
            "workflow_runs",
            "workflow_steps",
            "workflow_waits",
            "workflow_mail",
            "workflow_marks",
            "workflow_signals",
            "workflow_triggers",
            "workflow_store",
            "workflow_run_references",
            "workflow_pool_places",
            "workflow_opened_run_receipts",
        ),
        skip=("orchestration_v2_projection_metadata",),
        marks=(
            ("orchestration_events", "sequence"),
            ("orchestration_command_receipts", "result_sequence"),
        ),
        omit_columns=(
            ("scheduled_tasks", ("webhook_token", "webhook_secret")),
            ("workflow_waits", ("token",)),
        ),
        event_table="orchestration_events",
        event_driven_tables=("orchestration_v2_projection_*",),
        active_threads_query=(
            "select distinct thread_id from orchestration_v2_projection_runs "
            "where status in ('queued', 'preparing', 'starting', 'running', 'waiting')"
        ),
    ),
    DbSource(
        "codex-thread-history",
        HOME / ".codex/thread_history_1.sqlite",
        tables=("thread_turns", "thread_items", "thread_history_projection_state", "thread_realtime_items"),
    ),
    DbSource(
        "codex-state",
        HOME / ".codex/state_5.sqlite",
        tables=(
            "threads",
            "thread_dynamic_tools",
            "thread_spawn_edges",
            "thread_sections",
            "thread_attachments",
            "thread_read_receipts",
            "projects",
            "project_roots",
            "session_model_ids",
            "guardian_review_feedback",
        ),
    ),
    DbSource("codex-goals", HOME / ".codex/goals_1.sqlite", tables=("thread_goal*",)),
    DbSource("codex-queue", HOME / ".codex/queue_1.sqlite", tables=("queued_*",)),
    DbSource("codex-memories", HOME / ".codex/memories_1.sqlite", tables=("stage1_outputs", "jobs")),
    DbSource(
        "codex-app",
        HOME / ".codex/sqlite/codex-dev.db",
        tables=("local_thread_catalog*", "thread_timeline_ledger", "inbox_items", "automations", "automation_runs"),
    ),
    DbSource(
        "opencode",
        HOME / ".local/share/opencode/opencode.db",
        tables=(
            "session",
            "session_v2",
            "session_message",
            "session_part",
            "session_inbox",
            "message",
            "part",
            "todo",
            "project",
            "project_directory",
            "workspace",
            "worktree",
            "event",
            "instruction_blob",
            "instruction_entry",
            "blob",
            "blob_ref",
            "job",
            "schedule",
        ),
    ),
)
