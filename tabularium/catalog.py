"""Incremental SQLite analytics catalog and redacted chunk exporter."""

import hashlib
import json
import os
import sqlite3
import time
import zlib
from tabularium.zstd_compat import open_zstd_write
from datetime import datetime
from pathlib import Path

from tabularium.config import ROOT, SYNC_ZSTD_LEVEL
from tabularium.redact import redact_secrets

CATALOG_SCHEMA_VERSION = "2"
CHUNK_MAX_CHARS = 1800
CHUNK_OVERLAP = 200
EXPORT_BATCH_SIZE = 25000

CATALOG_TABLES = (
    "projection_projects",
    "orchestration_v2_projection_threads",
    "orchestration_v2_projection_runs",
    "orchestration_v2_projection_subagents",
    "orchestration_v2_projection_messages",
    "orchestration_v2_projection_turn_items",
)

EMBEDDABLE_ACTION_TYPES = frozenset(
    {
        "command_execution",
        "dynamic_tool",
        "file_change",
        "file_search",
        "web_search",
        "subagent",
        "error",
        "handoff",
        "todo_list",
        "user_input_request",
        "compaction",
    }
)


def parse_iso_duration(started_at: str | None, completed_at: str | None) -> float | None:
    if not started_at or not completed_at:
        return None
    try:
        start_dt = datetime.fromisoformat(started_at.replace("Z", "+00:00"))
        end_dt = datetime.fromisoformat(completed_at.replace("Z", "+00:00"))
        return round((end_dt - start_dt).total_seconds(), 3)
    except ValueError:
        return None


def parse_json_field(raw):
    if not raw or not isinstance(raw, str):
        return {}
    try:
        parsed = json.loads(raw)
        return parsed if isinstance(parsed, dict) else {}
    except json.JSONDecodeError:
        return {}


def stringify_compact(value, limit: int = 1200, redact: bool = False) -> str:
    if value is None:
        return ""
    if isinstance(value, str):
        text = value
    else:
        try:
            text = json.dumps(value, ensure_ascii=False, separators=(",", ":"))
        except TypeError:
            text = str(value)
    total_len = len(text)
    if redact:
        window = text[: limit + 256] if total_len > limit + 256 else text
        text = redact_secrets(window)
        if len(text) <= limit and total_len <= limit + 256:
            return text
        if len(text) > limit:
            return text[:limit] + f"... [+{max(0, total_len - limit)} chars]"
        return text + f"... [+{max(0, total_len - limit)} chars]"
    if total_len <= limit:
        return text
    return text[:limit] + f"... [+{total_len - limit} chars]"


def extract_file_paths(payload: dict) -> list[str]:
    paths: list[str] = []
    for key in ("fileName", "filePath", "path", "Path", "file_path", "TargetFile", "AbsolutePath"):
        val = payload.get(key)
        if isinstance(val, str) and val:
            paths.append(val)
    inp = payload.get("input")
    if isinstance(inp, dict):
        for key in ("path", "Path", "file_path", "filePath", "TargetFile", "AbsolutePath", "SearchPath"):
            val = inp.get(key)
            if isinstance(val, str) and val:
                paths.append(val)
    files = payload.get("files")
    if isinstance(files, list):
        for entry in files[:20]:
            if isinstance(entry, str) and entry:
                paths.append(entry)
            elif isinstance(entry, dict):
                candidate = entry.get("path") or entry.get("fileName")
                if isinstance(candidate, str) and candidate:
                    paths.append(candidate)
    seen: set[str] = set()
    unique: list[str] = []
    for path in paths:
        if path not in seen:
            seen.add(path)
            unique.append(path)
    return unique


def split_for_embedding(text: str, max_chars: int = CHUNK_MAX_CHARS, overlap: int = CHUNK_OVERLAP) -> list[str]:
    cleaned = text.strip()
    if not cleaned:
        return []
    if len(cleaned) <= max_chars:
        return [cleaned]
    chunks: list[str] = []
    start = 0
    total = len(cleaned)
    while start < total:
        end = min(total, start + max_chars)
        if end < total:
            split_at = cleaned.rfind("\n\n", start + max_chars // 2, end)
            if split_at == -1:
                split_at = cleaned.rfind("\n", start + max_chars // 2, end)
            if split_at == -1:
                split_at = cleaned.rfind(" ", start + max_chars // 2, end)
            if split_at > start:
                end = split_at
        part = cleaned[start:end].strip()
        if part:
            chunks.append(part)
        if end >= total:
            break
        start = max(end - overlap, start + 1)
    return chunks


def new_generation_id() -> str:
    return f"gen-{time.strftime('%Y%m%dT%H%M%SZ', time.gmtime())}-{time.time_ns() % 1000000:06d}"


def open_catalog(root: Path = ROOT) -> sqlite3.Connection:
    con = sqlite3.connect(root / "catalog.sqlite", timeout=30)
    con.execute("pragma journal_mode=WAL")
    con.execute("pragma synchronous=NORMAL")
    con.executescript(
        """
        create table if not exists meta(
            key text primary key,
            value text
        );
        create table if not exists projects(
            project_id text primary key,
            title text,
            workspace_root text,
            created_at text,
            updated_at text,
            deleted_at text
        );
        create table if not exists threads(
            thread_id text primary key,
            project_id text,
            title text,
            default_provider text,
            provider_instance_id text,
            model text,
            runtime_mode text,
            interaction_mode text,
            branch text,
            worktree_path text,
            parent_thread_id text,
            created_at text,
            updated_at text,
            archived_at text,
            deleted_at text
        );
        create index if not exists idx_threads_updated on threads(updated_at desc);
        create index if not exists idx_threads_project on threads(project_id);
        create index if not exists idx_threads_parent on threads(parent_thread_id);

        create table if not exists runs(
            run_id text primary key,
            thread_id text,
            ordinal int,
            provider text,
            provider_instance_id text,
            model text,
            status text,
            requested_at text,
            started_at text,
            completed_at text,
            duration_sec real
        );
        create index if not exists idx_runs_thread on runs(thread_id, ordinal);
        create index if not exists idx_runs_model on runs(model);

        create table if not exists messages(
            message_id text primary key,
            thread_id text,
            run_id text,
            node_id text,
            role text,
            created_at text,
            updated_at text,
            text_len int,
            attachment_count int,
            text text
        );
        create index if not exists idx_messages_thread on messages(thread_id, created_at);

        create table if not exists actions(
            item_id text primary key,
            thread_id text,
            run_id text,
            node_id text,
            parent_item_id text,
            ordinal int,
            type text,
            tool_name text,
            status text,
            title text,
            started_at text,
            completed_at text,
            updated_at text,
            duration_sec real,
            file_path text,
            input_preview text,
            output_preview text,
            summary text
        );
        create index if not exists idx_actions_thread on actions(thread_id, ordinal);
        create index if not exists idx_actions_type_tool on actions(type, tool_name, status);
        create index if not exists idx_actions_updated on actions(updated_at);

        create table if not exists subagents(
            subagent_id text primary key,
            parent_thread_id text,
            child_thread_id text,
            run_id text,
            provider text,
            provider_instance_id text,
            model text,
            role text,
            skill text,
            origin text,
            status text,
            started_at text,
            completed_at text,
            duration_sec real,
            title text,
            result_chars int
        );
        create index if not exists idx_subagents_parent on subagents(parent_thread_id);
        create index if not exists idx_subagents_child on subagents(child_thread_id);

        create table if not exists memory_chunks(
            seq integer primary key autoincrement,
            chunk_id text unique not null,
            content_sha256 text not null,
            redacted int not null default 1,
            kind text not null,
            thread_id text,
            parent_thread_id text,
            project_id text,
            project_title text,
            workspace_root text,
            run_id text,
            item_id text,
            provider text,
            model text,
            tool_name text,
            status text,
            file_paths text,
            created_at text,
            updated_at text,
            token_estimate int,
            raw_ref text not null,
            text text not null
        );
        create index if not exists idx_chunks_raw_ref on memory_chunks(raw_ref);
        create index if not exists idx_chunks_thread on memory_chunks(thread_id);
        create index if not exists idx_chunks_kind on memory_chunks(kind);

        create table if not exists deleted_chunks(
            seq integer primary key autoincrement,
            chunk_id text not null,
            deleted_seq int,
            deleted_at text not null
        );

        create virtual table if not exists search_fts using fts5(
            chunk_id unindexed,
            kind unindexed,
            thread_id unindexed,
            title,
            tool_name,
            file_paths,
            text,
            tokenize='unicode61'
        );
        """
    )
    del_cols = [col[1] for col in con.execute("pragma table_info(deleted_chunks)")]
    if "deleted_seq" not in del_cols:
        con.execute("alter table deleted_chunks add column deleted_seq int")
    con.execute(
        "insert or ignore into meta values('schema_version', ?)",
        (CATALOG_SCHEMA_VERSION,),
    )
    con.execute(
        "insert or ignore into meta values('catalog_generation', ?)",
        (new_generation_id(),),
    )
    con.commit()
    return con


def get_meta(con: sqlite3.Connection, key: str) -> str | None:
    row = con.execute("select value from meta where key=?", (key,)).fetchone()
    return row[0] if row else None


def set_meta(con: sqlite3.Connection, key: str, value: str) -> None:
    con.execute("insert or replace into meta values(?,?)", (key, value))


def iter_latest_versions(arc: sqlite3.Connection, table: str):
    prev_key = None
    best_seen = ""
    best_blob = None
    for key, seen_at, blob in arc.execute(
        "select key, seen_at, row from versions where tbl=?",
        (table,),
    ):
        if blob is None:
            continue
        if key != prev_key:
            if prev_key is not None and best_blob is not None:
                yield prev_key, best_seen, json.loads(zlib.decompress(best_blob))
            prev_key = key
            best_seen = seen_at
            best_blob = blob
        elif seen_at >= best_seen:
            best_seen = seen_at
            best_blob = blob
    if prev_key is not None and best_blob is not None:
        yield prev_key, best_seen, json.loads(zlib.decompress(best_blob))


def iter_changed_versions(arc: sqlite3.Connection, since_seen_at: str):
    wanted_tables = frozenset(CATALOG_TABLES)
    latest: dict[tuple[str, str], tuple[str, bytes]] = {}
    for tbl, key, seen_at, blob in arc.execute(
        "select tbl, key, seen_at, row from versions where seen_at >= ?",
        (since_seen_at,),
    ):
        if tbl not in wanted_tables or blob is None:
            continue
        prev = latest.get((tbl, key))
        if prev is None or seen_at >= prev[0]:
            latest[(tbl, key)] = (seen_at, blob)
    grouped: dict[str, list[tuple[str, str, dict]]] = {tbl: [] for tbl in CATALOG_TABLES}
    for (tbl, key), (seen_at, blob) in latest.items():
        grouped[tbl].append((key, seen_at, json.loads(zlib.decompress(blob))))
    return grouped


def upsert_project(cat: sqlite3.Connection, row: dict) -> None:
    cat.execute(
        """insert or replace into projects(project_id, title, workspace_root, created_at, updated_at, deleted_at)
           values(?,?,?,?,?,?)""",
        (
            row.get("project_id"),
            row.get("title"),
            row.get("workspace_root"),
            row.get("created_at"),
            row.get("updated_at"),
            row.get("deleted_at"),
        ),
    )


def upsert_thread(cat: sqlite3.Connection, row: dict) -> None:
    payload = parse_json_field(row.get("payload_json"))
    model_selection = payload.get("modelSelection") if isinstance(payload.get("modelSelection"), dict) else {}
    lineage = payload.get("lineage") if isinstance(payload.get("lineage"), dict) else {}
    parent_thread_id = lineage.get("parentThreadId")
    if not parent_thread_id:
        forked = payload.get("forkedFrom")
        if isinstance(forked, dict):
            parent_thread_id = forked.get("threadId")
    cat.execute(
        """insert or replace into threads(
               thread_id, project_id, title, default_provider, provider_instance_id, model,
               runtime_mode, interaction_mode, branch, worktree_path, parent_thread_id,
               created_at, updated_at, archived_at, deleted_at
           ) values(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)""",
        (
            row.get("thread_id"),
            row.get("project_id"),
            row.get("title") or payload.get("title"),
            row.get("default_provider"),
            row.get("provider_instance_id") or payload.get("providerInstanceId"),
            model_selection.get("model"),
            row.get("runtime_mode") or payload.get("runtimeMode"),
            row.get("interaction_mode") or payload.get("interactionMode"),
            payload.get("branch"),
            payload.get("worktreePath"),
            parent_thread_id,
            row.get("created_at") or payload.get("createdAt"),
            row.get("updated_at") or payload.get("updatedAt"),
            row.get("archived_at") or payload.get("archivedAt"),
            row.get("deleted_at") or payload.get("deletedAt"),
        ),
    )


def upsert_run(cat: sqlite3.Connection, row: dict) -> None:
    payload = parse_json_field(row.get("payload_json"))
    model_selection = payload.get("modelSelection") if isinstance(payload.get("modelSelection"), dict) else {}
    started_at = payload.get("startedAt") or row.get("requested_at")
    completed_at = row.get("completed_at") or payload.get("completedAt")
    cat.execute(
        """insert or replace into runs(
               run_id, thread_id, ordinal, provider, provider_instance_id, model,
               status, requested_at, started_at, completed_at, duration_sec
           ) values(?,?,?,?,?,?,?,?,?,?,?)""",
        (
            row.get("run_id"),
            row.get("thread_id"),
            row.get("ordinal"),
            row.get("provider"),
            row.get("provider_instance_id") or payload.get("providerInstanceId"),
            model_selection.get("model"),
            row.get("status"),
            row.get("requested_at") or payload.get("requestedAt"),
            started_at,
            completed_at,
            parse_iso_duration(started_at, completed_at),
        ),
    )


def upsert_subagent(cat: sqlite3.Connection, row: dict) -> None:
    payload = parse_json_field(row.get("payload_json"))
    prompt = payload.get("prompt") or ""
    role = prompt.split("Act as the ", 1)[1].split(" sub-agent", 1)[0] if prompt.startswith("Act as the ") else ""
    skill = prompt.split("Use the ", 1)[1].split(" skill", 1)[0] if "Use the " in prompt[:200] else ""
    model_selection = payload.get("modelSelection") if isinstance(payload.get("modelSelection"), dict) else {}
    model = payload.get("model") or model_selection.get("model") or row.get("provider")
    started_at = row.get("started_at") or payload.get("startedAt")
    completed_at = row.get("completed_at") or payload.get("completedAt")
    result = payload.get("result")
    result_chars = len(json.dumps(result, ensure_ascii=False)) if result else 0
    cat.execute(
        """insert or replace into subagents(
               subagent_id, parent_thread_id, child_thread_id, run_id, provider, provider_instance_id,
               model, role, skill, origin, status, started_at, completed_at, duration_sec, title, result_chars
           ) values(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)""",
        (
            row.get("subagent_id"),
            row.get("thread_id"),
            row.get("child_thread_id") or payload.get("childThreadId"),
            row.get("run_id"),
            row.get("provider"),
            row.get("provider_instance_id") or payload.get("providerInstanceId"),
            model,
            role,
            skill,
            row.get("origin") or payload.get("origin"),
            row.get("status") or payload.get("status"),
            started_at,
            completed_at,
            parse_iso_duration(started_at, completed_at),
            payload.get("title") or "",
            result_chars,
        ),
    )


def upsert_message(cat: sqlite3.Connection, row: dict) -> dict:
    payload = parse_json_field(row.get("payload_json"))
    text = payload.get("text")
    if not isinstance(text, str):
        text = row.get("search_text") or ""
    attachments = payload.get("attachments")
    attachment_count = len(attachments) if isinstance(attachments, list) else 0
    record = {
        "message_id": row.get("message_id"),
        "thread_id": row.get("thread_id"),
        "run_id": row.get("run_id"),
        "node_id": row.get("node_id"),
        "role": row.get("role") or payload.get("role"),
        "created_at": row.get("created_at") or payload.get("createdAt"),
        "updated_at": row.get("updated_at") or payload.get("updatedAt"),
        "text_len": len(text),
        "attachment_count": attachment_count,
        "text": text,
    }
    cat.execute(
        """insert or replace into messages(
               message_id, thread_id, run_id, node_id, role, created_at, updated_at,
               text_len, attachment_count, text
           ) values(?,?,?,?,?,?,?,?,?,?)""",
        tuple(record.values()),
    )
    return record


def extract_action_record(row: dict) -> tuple[dict, list[str], str]:
    payload = parse_json_field(row.get("payload_json"))
    item_type = row.get("type") or payload.get("type") or "unknown"
    tool_name = payload.get("toolName") or item_type
    file_paths = extract_file_paths(payload)
    file_path = file_paths[0] if file_paths else ""
    started_at = payload.get("startedAt")
    completed_at = payload.get("completedAt")
    updated_at = row.get("updated_at") or payload.get("updatedAt")
    title = payload.get("title") or ""
    input_preview = ""
    output_preview = ""
    redacted_input = ""
    redacted_output = ""
    summary = ""

    if item_type == "command_execution":
        input_preview = stringify_compact(payload.get("input"), 1200)
        output_preview = stringify_compact(payload.get("output"), 1200)
        redacted_input = stringify_compact(payload.get("input"), 1200, redact=True)
        redacted_output = stringify_compact(payload.get("output"), 1200, redact=True)
        summary = f"$ {input_preview[:240]}" if input_preview else title
    elif item_type == "dynamic_tool":
        input_preview = stringify_compact(payload.get("input"), 1200)
        output_preview = stringify_compact(payload.get("output"), 1200)
        redacted_input = stringify_compact(payload.get("input"), 1200, redact=True)
        redacted_output = stringify_compact(payload.get("output"), 1200, redact=True)
        summary = f"{tool_name}: {title or input_preview[:200]}"
    elif item_type == "file_change":
        input_preview = file_path
        output_preview = stringify_compact(payload.get("diffStr"), 1800)
        redacted_input = file_path
        redacted_output = stringify_compact(payload.get("diffStr"), 1800, redact=True)
        summary = f"edit {file_path}" if file_path else title
    elif item_type == "file_search":
        input_preview = stringify_compact(payload.get("pattern"), 400)
        output_preview = stringify_compact(payload.get("results"), 800)
        redacted_input = stringify_compact(payload.get("pattern"), 400, redact=True)
        redacted_output = stringify_compact(payload.get("results"), 800, redact=True)
        summary = f"search files: {input_preview}"
    elif item_type == "web_search":
        input_preview = stringify_compact(payload.get("patterns"), 400)
        output_preview = stringify_compact(payload.get("results"), 800)
        redacted_input = stringify_compact(payload.get("patterns"), 400, redact=True)
        redacted_output = stringify_compact(payload.get("results"), 800, redact=True)
        summary = f"web search: {input_preview}"
    elif item_type == "subagent":
        input_preview = stringify_compact(payload.get("prompt"), 1200)
        output_preview = stringify_compact(payload.get("result"), 1200)
        redacted_input = stringify_compact(payload.get("prompt"), 1200, redact=True)
        redacted_output = stringify_compact(payload.get("result"), 1200, redact=True)
        summary = f"subagent {title or payload.get('childThreadId') or ''}".strip()
    elif item_type == "error":
        output_preview = stringify_compact(payload.get("failure"), 1200)
        redacted_output = stringify_compact(payload.get("failure"), 1200, redact=True)
        summary = f"error: {output_preview[:240]}"
    elif item_type == "handoff":
        summary = stringify_compact(payload.get("summary"), 1200) or title
        redacted_output = stringify_compact(payload.get("summary"), 1200, redact=True)
    elif item_type == "todo_list":
        output_preview = stringify_compact(payload.get("steps"), 1200)
        redacted_output = stringify_compact(payload.get("steps"), 1200, redact=True)
        summary = title or "todo_list"
    elif item_type == "user_input_request":
        input_preview = stringify_compact(payload.get("questions"), 800)
        output_preview = stringify_compact(payload.get("questionAnswer"), 800)
        redacted_input = stringify_compact(payload.get("questions"), 800, redact=True)
        redacted_output = stringify_compact(payload.get("questionAnswer"), 800, redact=True)
        summary = title or input_preview[:240]
    elif item_type == "compaction":
        before = payload.get("beforeTokenCount")
        after = payload.get("afterTokenCount")
        summary = f"compaction {before} -> {after}"
    elif item_type == "reasoning":
        summary = stringify_compact(payload.get("text"), 600)
    elif item_type in ("user_message", "assistant_message"):
        summary = stringify_compact(payload.get("text"), 600)
    else:
        summary = title or stringify_compact(payload.get("message") or payload.get("summary"), 600)

    record = {
        "item_id": row.get("turn_item_id"),
        "thread_id": row.get("thread_id"),
        "run_id": row.get("run_id"),
        "node_id": row.get("node_id"),
        "parent_item_id": row.get("parent_item_id"),
        "ordinal": row.get("ordinal"),
        "type": item_type,
        "tool_name": tool_name,
        "status": row.get("status") or payload.get("status"),
        "title": title,
        "started_at": started_at,
        "completed_at": completed_at,
        "updated_at": updated_at,
        "duration_sec": parse_iso_duration(started_at, completed_at),
        "file_path": file_path,
        "input_preview": input_preview,
        "output_preview": output_preview,
        "summary": summary,
    }
    chunk_text = format_action_chunk_text(record, redacted_input, redacted_output)
    return record, file_paths, chunk_text


def upsert_action(cat: sqlite3.Connection, row: dict) -> tuple[dict, list[str], str]:
    record, file_paths, chunk_text = extract_action_record(row)
    cat.execute(
        """insert or replace into actions(
               item_id, thread_id, run_id, node_id, parent_item_id, ordinal, type, tool_name,
               status, title, started_at, completed_at, updated_at, duration_sec,
               file_path, input_preview, output_preview, summary
           ) values(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)""",
        tuple(record.values()),
    )
    return record, file_paths, chunk_text


def build_context_caches(cat: sqlite3.Connection):
    projects = {
        pid: (title or "", ws or "")
        for pid, title, ws in cat.execute("select project_id, title, workspace_root from projects")
    }
    threads = {
        tid: (pid, title or "", prov or "", model or "", parent or "")
        for tid, pid, title, prov, model, parent in cat.execute(
            "select thread_id, project_id, title, default_provider, model, parent_thread_id from threads"
        )
    }
    runs = {
        rid: (prov or "", model or "")
        for rid, prov, model in cat.execute("select run_id, provider, model from runs")
    }
    return projects, threads, runs


def sync_entity_chunks(
    cat: sqlite3.Connection,
    raw_ref: str,
    base_chunk_id: str,
    kind: str,
    title: str,
    text: str,
    metadata: dict,
    now_iso: str,
) -> tuple[int, int]:
    redacted_text = redact_secrets(text)
    parts = split_for_embedding(redacted_text)
    existing = {
        cid: (seq, sha, proj, mdl, stat)
        for seq, cid, sha, proj, mdl, stat in cat.execute(
            "select seq, chunk_id, content_sha256, project_title, model, status from memory_chunks where raw_ref=?",
            (raw_ref,),
        )
    }
    desired_ids: set[str] = set()
    upserted = 0
    unchanged = 0
    file_paths_json = json.dumps(metadata.get("file_paths") or [], ensure_ascii=False)
    file_paths_text = " ".join(metadata.get("file_paths") or [])
    clean_title = redact_secrets(title)

    for idx, part in enumerate(parts):
        chunk_id = base_chunk_id if len(parts) == 1 else f"{base_chunk_id}#{idx}"
        desired_ids.add(chunk_id)
        sha = hashlib.sha256(part.encode("utf-8")).hexdigest()
        prev = existing.get(chunk_id)
        if prev is not None and prev[1] == sha:
            prev_seq, _, prev_proj, prev_mdl, prev_stat = prev
            if (prev_proj, prev_mdl, prev_stat) != (
                metadata.get("project_title"),
                metadata.get("model"),
                metadata.get("status"),
            ):
                cat.execute(
                    """update memory_chunks
                       set project_id=?, project_title=?, workspace_root=?, provider=?, model=?,
                           status=?, updated_at=?
                       where seq=?""",
                    (
                        metadata.get("project_id"),
                        metadata.get("project_title"),
                        metadata.get("workspace_root"),
                        metadata.get("provider"),
                        metadata.get("model"),
                        metadata.get("status"),
                        metadata.get("updated_at"),
                        prev_seq,
                    ),
                )
            unchanged += 1
            continue
        if prev is not None:
            prev_seq = prev[0]
            cat.execute("delete from memory_chunks where seq=?", (prev_seq,))
            cat.execute("delete from search_fts where rowid=?", (prev_seq,))
        token_estimate = max(1, len(part) // 4)
        cur = cat.execute(
            """insert into memory_chunks(
                   chunk_id, content_sha256, redacted, kind, thread_id, parent_thread_id,
                   project_id, project_title, workspace_root, run_id, item_id, provider, model,
                   tool_name, status, file_paths, created_at, updated_at, token_estimate, raw_ref, text
               ) values(?,?,1,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)""",
            (
                chunk_id,
                sha,
                kind,
                metadata.get("thread_id"),
                metadata.get("parent_thread_id"),
                metadata.get("project_id"),
                metadata.get("project_title"),
                metadata.get("workspace_root"),
                metadata.get("run_id"),
                metadata.get("item_id"),
                metadata.get("provider"),
                metadata.get("model"),
                metadata.get("tool_name"),
                metadata.get("status"),
                file_paths_json,
                metadata.get("created_at"),
                metadata.get("updated_at"),
                token_estimate,
                raw_ref,
                part,
            ),
        )
        new_seq = cur.lastrowid
        cat.execute(
            "insert into search_fts(rowid, chunk_id, kind, thread_id, title, tool_name, file_paths, text) "
            "values(?,?,?,?,?,?,?,?)",
            (
                new_seq,
                chunk_id,
                kind,
                metadata.get("thread_id") or "",
                clean_title,
                metadata.get("tool_name") or "",
                file_paths_text,
                part,
            ),
        )
        upserted += 1

    for stale_id in set(existing) - desired_ids:
        stale_seq = existing[stale_id][0]
        cat.execute("delete from memory_chunks where seq=?", (stale_seq,))
        cat.execute("delete from search_fts where rowid=?", (stale_seq,))
        cat.execute(
            "insert into deleted_chunks(chunk_id, deleted_seq, deleted_at) values(?,?,?)",
            (stale_id, stale_seq, now_iso),
        )

    return upserted, unchanged


def build_chunk_metadata(
    thread_id: str | None,
    run_id: str | None,
    projects: dict,
    threads: dict,
    runs: dict,
    **extra,
) -> tuple[str, dict]:
    pid, t_title, t_prov, t_model, parent_tid = threads.get(thread_id, (None, "", "", "", ""))
    p_title, ws = projects.get(pid, ("", "")) if pid else ("", "")
    r_prov, r_model = runs.get(run_id, ("", "")) if run_id else ("", "")
    meta = {
        "thread_id": thread_id,
        "parent_thread_id": parent_tid or None,
        "project_id": pid,
        "project_title": p_title,
        "workspace_root": ws,
        "run_id": run_id,
        "provider": r_prov or t_prov,
        "model": r_model or t_model,
        **extra,
    }
    return t_title, meta


def format_action_chunk_text(record: dict, redacted_input: str = "", redacted_output: str = "") -> str:
    lines = []
    header = f"[{record['type']}]"
    if record["tool_name"] and record["tool_name"] != record["type"]:
        header += f" {record['tool_name']}"
    if record["status"]:
        header += f" ({record['status']})"
    if record["title"]:
        header += f": {redact_secrets(record['title'])}"
    lines.append(header)
    if record["file_path"]:
        lines.append(f"File: {record['file_path']}")
    inp = redacted_input or redact_secrets(record["input_preview"])
    out = redacted_output or redact_secrets(record["output_preview"])
    if inp:
        lines.append(f"Input: {inp}")
    if out:
        lines.append(f"Output: {out}")
    elif record["summary"]:
        lines.append(redact_secrets(record["summary"]))
    return "\n".join(lines)


def write_immutable_jsonl_zst(tmp_dir: Path, target: Path, objects: list[dict]) -> bool:
    if target.exists():
        return False
    target.parent.mkdir(parents=True, exist_ok=True)
    tmp_dir.mkdir(exist_ok=True)
    tmp = tmp_dir / f"{os.getpid()}.{time.time_ns()}.zst"
    with open(tmp, "wb") as raw:
        with open_zstd_write(raw, level=SYNC_ZSTD_LEVEL) as out:
            for obj in objects:
                out.write((json.dumps(obj, ensure_ascii=False, separators=(",", ":")) + "\n").encode("utf-8"))
        raw.flush()
        os.fsync(raw.fileno())
    os.replace(tmp, target)
    return True


def export_new_chunk_segments(root: Path, cat: sqlite3.Connection) -> dict:
    generation = get_meta(cat, "catalog_generation") or new_generation_id()
    set_meta(cat, "catalog_generation", generation)
    last_seq = int(get_meta(cat, "last_exported_chunk_seq") or "0")
    last_del_seq = int(get_meta(cat, "last_exported_delete_seq") or "0")
    day = time.strftime("%Y-%m-%d", time.gmtime())
    seg_dir = root / "sync" / "chunks" / generation / day
    tmp_dir = root / "tmp-catalog"
    if tmp_dir.is_dir():
        for leftover in tmp_dir.iterdir():
            leftover.unlink(missing_ok=True)
    exported = 0
    exported_deletes = 0
    files_written = 0
    cursor_seq = last_seq
    cursor_del_seq = last_del_seq

    cols = (
        "seq",
        "chunk_id",
        "content_sha256",
        "redacted",
        "kind",
        "thread_id",
        "parent_thread_id",
        "project_id",
        "project_title",
        "workspace_root",
        "run_id",
        "item_id",
        "provider",
        "model",
        "tool_name",
        "status",
        "file_paths",
        "created_at",
        "updated_at",
        "token_estimate",
        "raw_ref",
        "text",
    )

    while True:
        rows = cat.execute(
            f"select {', '.join(cols)} from memory_chunks where seq > ? order by seq limit ?",
            (cursor_seq, EXPORT_BATCH_SIZE),
        ).fetchall()
        if not rows:
            break
        seq_from = rows[0][0]
        seq_to = rows[-1][0]
        target = seg_dir / f"{seq_from:09d}-{seq_to:09d}.jsonl.zst"
        objects = []
        for row in rows:
            obj = dict(zip(cols, row))
            obj["op"] = "upsert"
            obj["generation"] = generation
            obj["file_paths"] = json.loads(obj["file_paths"]) if obj["file_paths"] else []
            obj["redacted"] = bool(obj["redacted"])
            objects.append(obj)
        wrote = write_immutable_jsonl_zst(tmp_dir, target, objects)
        cursor_seq = seq_to
        if wrote:
            exported += len(rows)
            files_written += 1
        set_meta(cat, "last_exported_chunk_seq", str(cursor_seq))
        cat.commit()

    while True:
        del_rows = cat.execute(
            "select seq, chunk_id, deleted_seq, deleted_at from deleted_chunks where seq > ? order by seq limit ?",
            (cursor_del_seq, EXPORT_BATCH_SIZE),
        ).fetchall()
        if not del_rows:
            break
        del_from = del_rows[0][0]
        del_to = del_rows[-1][0]
        target = seg_dir / f"tombstones-{del_from:09d}-{del_to:09d}.jsonl.zst"
        objects = [
            {
                "op": "delete",
                "generation": generation,
                "del_seq": dseq,
                "deleted_seq": deleted_seq,
                "chunk_id": cid,
                "deleted_at": deleted_at,
            }
            for dseq, cid, deleted_seq, deleted_at in del_rows
        ]
        wrote = write_immutable_jsonl_zst(tmp_dir, target, objects)
        cursor_del_seq = del_to
        if wrote:
            exported_deletes += len(del_rows)
            files_written += 1
        set_meta(cat, "last_exported_delete_seq", str(cursor_del_seq))
        cat.commit()

    return {
        "generation": generation,
        "exported_chunks": exported,
        "exported_deletes": exported_deletes,
        "chunk_segments": files_written,
        "last_seq": cursor_seq,
        "last_del_seq": cursor_del_seq,
    }


def sync_catalog(root: Path = ROOT, rebuild: bool = False, export_segments: bool = True) -> dict:
    db_path = root / "db" / "t3code.sqlite"
    if not db_path.exists():
        db_path = root / "db" / "t3.sqlite"
    if not db_path.exists():
        return {"skipped": "no session database found"}
    started = time.perf_counter()
    catalog_path = root / "catalog.sqlite"
    arc_check = sqlite3.connect(f"{db_path.resolve().as_uri()}?mode=ro", uri=True, timeout=30)
    try:
        has_pruned_rows = arc_check.execute("select 1 from versions where row is null limit 1").fetchone() is not None
    finally:
        arc_check.close()
    thin_cat_marker = None
    if catalog_path.exists():
        cat_check = sqlite3.connect(f"{catalog_path.resolve().as_uri()}?mode=ro", uri=True, timeout=30)
        try:
            row = cat_check.execute("select value from meta where key='thin_pruned_at'").fetchone()
            thin_cat_marker = row[0] if row and row[0] else None
        except sqlite3.Error:
            thin_cat_marker = None
        finally:
            cat_check.close()

    if (rebuild or not catalog_path.exists()) and (has_pruned_rows or thin_cat_marker):
        raise RuntimeError(
            "cannot build or rebuild catalog from thin-pruned database; restore from cloud sync/chunks or unpruned backup"
        )

    if rebuild and catalog_path.exists():
        for suffix in ("", "-wal", "-shm"):
            Path(str(catalog_path) + suffix).unlink(missing_ok=True)

    cat = open_catalog(root)
    arc = sqlite3.connect(f"{db_path.resolve().as_uri()}?mode=ro", uri=True, timeout=30)
    last_seen = None if rebuild else get_meta(cat, "last_t3_seen_at")
    if last_seen is None and has_pruned_rows:
        arc.close()
        cat.close()
        raise RuntimeError(
            "cannot run full catalog build from thin-pruned database; restore from cloud sync/chunks or unpruned backup"
        )
    now_iso = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
    stats = {
        "mode": "full" if last_seen is None else "incremental",
        "projects": 0,
        "threads": 0,
        "runs": 0,
        "subagents": 0,
        "messages": 0,
        "actions": 0,
        "chunks_upserted": 0,
        "chunks_unchanged": 0,
    }
    max_seen = last_seen or ""

    try:
        if last_seen is None:
            for _, seen_at, row in iter_latest_versions(arc, "projection_projects"):
                upsert_project(cat, row)
                stats["projects"] += 1
                max_seen = max(max_seen, seen_at)
            for _, seen_at, row in iter_latest_versions(arc, "orchestration_v2_projection_threads"):
                upsert_thread(cat, row)
                stats["threads"] += 1
                max_seen = max(max_seen, seen_at)
            for _, seen_at, row in iter_latest_versions(arc, "orchestration_v2_projection_runs"):
                upsert_run(cat, row)
                stats["runs"] += 1
                max_seen = max(max_seen, seen_at)
            for _, seen_at, row in iter_latest_versions(arc, "orchestration_v2_projection_subagents"):
                upsert_subagent(cat, row)
                stats["subagents"] += 1
                max_seen = max(max_seen, seen_at)
            cat.commit()

            projects, threads, runs = build_context_caches(cat)

            for key, seen_at, row in iter_latest_versions(arc, "orchestration_v2_projection_messages"):
                rec = upsert_message(cat, row)
                stats["messages"] += 1
                max_seen = max(max_seen, seen_at)
                if rec["message_id"]:
                    t_title, meta = build_chunk_metadata(
                        rec["thread_id"],
                        rec["run_id"],
                        projects,
                        threads,
                        runs,
                        item_id=rec["message_id"],
                        created_at=rec["created_at"],
                        updated_at=rec["updated_at"],
                    )
                    kind = "user_message" if rec["role"] == "user" else "assistant_message"
                    up, un = sync_entity_chunks(
                        cat,
                        f"db:t3:orchestration_v2_projection_messages:{key}",
                        f"t3:msg:{rec['message_id']}",
                        kind,
                        t_title,
                        rec["text"],
                        meta,
                        now_iso,
                    )
                    stats["chunks_upserted"] += up
                    stats["chunks_unchanged"] += un
                if stats["messages"] % 2000 == 0:
                    cat.commit()
            cat.commit()

            for key, seen_at, row in iter_latest_versions(arc, "orchestration_v2_projection_turn_items"):
                rec, file_paths, chunk_text = upsert_action(cat, row)
                stats["actions"] += 1
                max_seen = max(max_seen, seen_at)
                if rec["type"] in EMBEDDABLE_ACTION_TYPES and rec["item_id"]:
                    t_title, meta = build_chunk_metadata(
                        rec["thread_id"],
                        rec["run_id"],
                        projects,
                        threads,
                        runs,
                        item_id=rec["item_id"],
                        tool_name=rec["tool_name"],
                        status=rec["status"],
                        file_paths=file_paths,
                        created_at=rec["started_at"] or rec["updated_at"],
                        updated_at=rec["updated_at"],
                    )
                    up, un = sync_entity_chunks(
                        cat,
                        f"db:t3:orchestration_v2_projection_turn_items:{key}",
                        f"t3:act:{rec['item_id']}",
                        rec["type"],
                        rec["title"] or t_title,
                        chunk_text,
                        meta,
                        now_iso,
                    )
                    stats["chunks_upserted"] += up
                    stats["chunks_unchanged"] += un
                if stats["actions"] % 5000 == 0:
                    cat.commit()
            cat.commit()
        else:
            grouped = iter_changed_versions(arc, last_seen)
            for _, seen_at, row in grouped["projection_projects"]:
                upsert_project(cat, row)
                stats["projects"] += 1
                max_seen = max(max_seen, seen_at)
            for _, seen_at, row in grouped["orchestration_v2_projection_threads"]:
                upsert_thread(cat, row)
                stats["threads"] += 1
                max_seen = max(max_seen, seen_at)
            for _, seen_at, row in grouped["orchestration_v2_projection_runs"]:
                upsert_run(cat, row)
                stats["runs"] += 1
                max_seen = max(max_seen, seen_at)
            for _, seen_at, row in grouped["orchestration_v2_projection_subagents"]:
                upsert_subagent(cat, row)
                stats["subagents"] += 1
                max_seen = max(max_seen, seen_at)

            projects, threads, runs = build_context_caches(cat)

            for key, seen_at, row in grouped["orchestration_v2_projection_messages"]:
                rec = upsert_message(cat, row)
                stats["messages"] += 1
                max_seen = max(max_seen, seen_at)
                if rec["message_id"]:
                    t_title, meta = build_chunk_metadata(
                        rec["thread_id"],
                        rec["run_id"],
                        projects,
                        threads,
                        runs,
                        item_id=rec["message_id"],
                        created_at=rec["created_at"],
                        updated_at=rec["updated_at"],
                    )
                    kind = "user_message" if rec["role"] == "user" else "assistant_message"
                    up, un = sync_entity_chunks(
                        cat,
                        f"db:t3:orchestration_v2_projection_messages:{key}",
                        f"t3:msg:{rec['message_id']}",
                        kind,
                        t_title,
                        rec["text"],
                        meta,
                        now_iso,
                    )
                    stats["chunks_upserted"] += up
                    stats["chunks_unchanged"] += un

            for key, seen_at, row in grouped["orchestration_v2_projection_turn_items"]:
                rec, file_paths, chunk_text = upsert_action(cat, row)
                stats["actions"] += 1
                max_seen = max(max_seen, seen_at)
                if rec["type"] in EMBEDDABLE_ACTION_TYPES and rec["item_id"]:
                    t_title, meta = build_chunk_metadata(
                        rec["thread_id"],
                        rec["run_id"],
                        projects,
                        threads,
                        runs,
                        item_id=rec["item_id"],
                        tool_name=rec["tool_name"],
                        status=rec["status"],
                        file_paths=file_paths,
                        created_at=rec["started_at"] or rec["updated_at"],
                        updated_at=rec["updated_at"],
                    )
                    up, un = sync_entity_chunks(
                        cat,
                        f"db:t3:orchestration_v2_projection_turn_items:{key}",
                        f"t3:act:{rec['item_id']}",
                        rec["type"],
                        rec["title"] or t_title,
                        chunk_text,
                        meta,
                        now_iso,
                    )
                    stats["chunks_upserted"] += up
                    stats["chunks_unchanged"] += un

        if max_seen:
            set_meta(cat, "last_t3_seen_at", max_seen)
        set_meta(cat, "last_synced_at", now_iso)
        cat.commit()

        if export_segments:
            export_stats = export_new_chunk_segments(root, cat)
            stats.update(export_stats)
    finally:
        arc.close()
        cat.close()

    stats["seconds"] = round(time.perf_counter() - started, 2)
    return stats
