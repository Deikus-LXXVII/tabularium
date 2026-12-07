"""Local archive status, thread viewer, FTS search, and sync diagnostics."""

import json
import os
import sqlite3
import time
from datetime import datetime, timedelta, timezone
from pathlib import Path

from tabularium.config import DEFAULT_REMOTE, INTERVAL, ROOT
from tabularium.mirror import open_index, read_row


def dir_stats(path: Path) -> tuple[int, int]:
    if not path.is_dir():
        return 0, 0
    count = 0
    total = 0
    for dirpath, _, names in os.walk(path):
        for name in names:
            try:
                total += Path(dirpath, name).stat().st_size
                count += 1
            except OSError:
                pass
    return count, total


def require_catalog(root: Path = ROOT) -> sqlite3.Connection:
    path = root / "catalog.sqlite"
    if not path.exists():
        raise SystemExit(f"{path} does not exist yet. Run `archive.py index` first.")
    return sqlite3.connect(f"file:{path}?mode=ro", uri=True)


def print_status(root: Path = ROOT, exact: bool = False) -> None:
    index = open_index(root)
    n_runs, last, slowest = index.execute("select count(*), max(started), max(seconds) from runs").fetchone()
    print(f"archive: {root}")
    last_str = time.strftime("%Y-%m-%d %H:%M", time.localtime(last)) if last else "never"
    print(f"runs: {n_runs}, last {last_str}, slowest {slowest} s")
    if last and time.time() - last > 6 * INTERVAL:
        print(f"  STALE: no run for {(time.time() - last) / 3600:.1f} h. Is the job installed and the volume mounted?")
    for store, count, size in index.execute(
        "select store, count(*), sum(size) from files group by store order by store"
    ):
        print(f"  files {store}: {count} files, {(size or 0) / 1e6:.0f} MB")
    packed_count, packed_bytes = dir_stats(root / "packed")
    print(f"  compressed: {packed_count} files, {packed_bytes / 1e6:.0f} MB on disk")
    for db_file in sorted((root / "db").glob("*.sqlite")):
        cached = None if exact else index.execute(
            "select row_count, version_count from db_stats where name=?",
            (db_file.stem,),
        ).fetchone()
        if cached:
            keys, versions = cached
        else:
            con = sqlite3.connect(f"file:{db_file}?mode=ro", uri=True)
            versions, keys = con.execute("select count(*), count(distinct tbl || key) from versions").fetchone()
            con.close()
            index.execute(
                "insert or replace into db_stats values(?,?,?,?)",
                (db_file.stem, keys, versions, time.time()),
            )
            index.commit()
        print(f"  db {db_file.stem}: {keys} rows, {versions} versions, {db_file.stat().st_size / 1e6:.0f} MB")

    sync_db_count, sync_db_bytes = dir_stats(root / "sync" / "db")
    sync_chunk_count, sync_chunk_bytes = dir_stats(root / "sync" / "chunks")
    if sync_db_count or sync_chunk_count:
        print(
            f"  sync segments: db={sync_db_count} ({sync_db_bytes / 1e6:.1f} MB), "
            f"chunks={sync_chunk_count} ({sync_chunk_bytes / 1e6:.1f} MB)"
        )

    cat_path = root / "catalog.sqlite"
    if cat_path.exists():
        cat = sqlite3.connect(f"file:{cat_path}?mode=ro", uri=True)
        counts = {
            name: cat.execute(f"select count(*) from {name}").fetchone()[0]
            for name in ("projects", "threads", "runs", "messages", "actions", "subagents", "memory_chunks")
        }
        last_seq = cat.execute("select value from meta where key='last_exported_chunk_seq'").fetchone()
        thin_row = cat.execute("select value from meta where key='thin_pruned_at'").fetchone()
        cat.close()
        thin_note = f", thin-mode pruned {thin_row[0]}" if thin_row and thin_row[0] else ""
        print(
            f"  catalog ({cat_path.stat().st_size / 1e6:.0f} MB{thin_note}): "
            f"{counts['threads']} threads, {counts['runs']} runs, {counts['messages']} messages, "
            f"{counts['actions']} actions, {counts['subagents']} subagents, "
            f"{counts['memory_chunks']} memory_chunks (exported_seq={last_seq[0] if last_seq else 0})"
        )

    row = index.execute("select stats from runs order by started desc limit 1").fetchone()
    if row:
        for name, stats in json.loads(row[0]).items():
            if isinstance(stats, dict):
                if stats.get("skipped_tables"):
                    print(f"  not archived from {name}: {', '.join(stats['skipped_tables'])}")
                if stats.get("error") or stats.get("errors"):
                    print(f"  LAST RUN FAILED for {name}: {stats}")
    index.close()


def latest_rows(db_name: str, table: str, root: Path = ROOT) -> list[dict]:
    con = sqlite3.connect(f"file:{root / 'db' / f'{db_name}.sqlite'}?mode=ro", uri=True)
    prev_key = None
    best_seen = ""
    best_blob = None
    out = []
    for key, seen_at, blob in con.execute(
        "select key, seen_at, row from versions where tbl=?",
        (table,),
    ):
        if blob is None:
            continue
        if key != prev_key:
            if prev_key is not None and best_blob is not None:
                out.append(read_row(best_blob))
            prev_key = key
            best_seen = seen_at
            best_blob = blob
        elif seen_at >= best_seen:
            best_seen = seen_at
            best_blob = blob
    if prev_key is not None and best_blob is not None:
        out.append(read_row(best_blob))
    con.close()
    return out


def delegations(root: Path = ROOT) -> list[dict]:
    cat_path = root / "catalog.sqlite"
    if cat_path.exists():
        cat = sqlite3.connect(f"file:{cat_path}?mode=ro", uri=True)
        rows = cat.execute(
            """select started_at, model, role, skill, status, duration_sec, result_chars,
                      parent_thread_id, child_thread_id, title
               from subagents order by started_at"""
        ).fetchall()
        cat.close()
        return [
            {
                "started": (started or "")[:16],
                "model": model or "",
                "role": role or "",
                "skill": skill or "",
                "status": status or "",
                "minutes": round(duration / 60, 1) if duration is not None else "",
                "result_chars": result_chars or 0,
                "parent": parent or "",
                "child": child or "",
                "title": (title or "").replace("\t", " "),
            }
            for started, model, role, skill, status, duration, result_chars, parent, child, title in rows
        ]
    out = []
    for row in latest_rows("t3", "orchestration_v2_projection_subagents", root=root):
        payload = json.loads(row["payload_json"])
        prompt = payload.get("prompt") or ""
        role = prompt.split("Act as the ", 1)[1].split(" sub-agent", 1)[0] if prompt.startswith("Act as the ") else ""
        skill = prompt.split("Use the ", 1)[1].split(" skill", 1)[0] if "Use the " in prompt[:200] else ""
        minutes: float | str = ""
        if payload.get("startedAt") and payload.get("completedAt"):
            parse_t = lambda v: time.mktime(time.strptime(v[:19], "%Y-%m-%dT%H:%M:%S"))
            minutes = round((parse_t(payload["completedAt"]) - parse_t(payload["startedAt"])) / 60, 1)
        out.append(
            {
                "started": (payload.get("startedAt") or "")[:16],
                "model": payload.get("model") or row["provider"],
                "role": role,
                "skill": skill,
                "status": payload.get("status"),
                "minutes": minutes,
                "result_chars": len(json.dumps(payload.get("result"))) if payload.get("result") else 0,
                "parent": row["thread_id"],
                "child": row["child_thread_id"] or "",
                "title": (payload.get("title") or "").replace("\t", " "),
            }
        )
    return sorted(out, key=lambda item: item["started"])


def list_threads(
    root: Path = ROOT,
    project: str | None = None,
    model: str | None = None,
    provider: str | None = None,
    limit: int = 30,
) -> list[dict]:
    cat = require_catalog(root)
    clauses = []
    params: list = []
    if project:
        clauses.append("(p.title like ? or p.workspace_root like ? or t.project_id = ?)")
        params.extend([f"%{project}%", f"%{project}%", project])
    if model:
        clauses.append("t.model like ?")
        params.append(f"%{model}%")
    if provider:
        clauses.append("(t.default_provider like ? or t.provider_instance_id like ?)")
        params.extend([f"%{provider}%", f"%{provider}%"])
    where_sql = ("where " + " and ".join(clauses)) if clauses else ""
    params.append(limit)
    rows = cat.execute(
        f"""select t.thread_id, t.title, p.title, t.default_provider, t.model,
                   t.created_at, t.updated_at, t.parent_thread_id,
                   (select count(*) from messages m where m.thread_id = t.thread_id) as msg_cnt,
                   (select count(*) from actions a where a.thread_id = t.thread_id
                    and a.type not in ('user_message', 'assistant_message', 'reasoning')) as act_cnt
            from threads t
            left join projects p on p.project_id = t.project_id
            {where_sql}
            order by t.updated_at desc
            limit ?""",
        params,
    ).fetchall()
    cat.close()
    return [
        {
            "thread_id": tid,
            "title": title or "",
            "project": proj or "",
            "provider": prov or "",
            "model": mdl or "",
            "created_at": created or "",
            "updated_at": updated or "",
            "parent_thread_id": parent or "",
            "messages": msg_cnt,
            "actions": act_cnt,
        }
        for tid, title, proj, prov, mdl, created, updated, parent, msg_cnt, act_cnt in rows
    ]


def resolve_thread_id(cat: sqlite3.Connection, prefix: str) -> str:
    exact = cat.execute("select thread_id from threads where thread_id = ?", (prefix,)).fetchone()
    if exact:
        return exact[0]
    matches = [
        r[0]
        for r in cat.execute("select thread_id from threads where thread_id like ? limit 5", (f"{prefix}%",))
    ]
    if len(matches) == 1:
        return matches[0]
    if not matches:
        raise SystemExit(f"thread not found: {prefix}")
    raise SystemExit(f"ambiguous thread prefix {prefix}: {', '.join(matches)}")


def load_thread_detail(
    root: Path,
    thread_prefix: str,
    include_tools: bool = True,
    include_reasoning: bool = False,
) -> dict:
    cat = require_catalog(root)
    thread_id = resolve_thread_id(cat, thread_prefix)
    thread_row = cat.execute(
        """select t.thread_id, t.title, p.title, p.workspace_root, t.default_provider, t.model,
                  t.branch, t.created_at, t.updated_at, t.parent_thread_id
           from threads t left join projects p on p.project_id = t.project_id
           where t.thread_id = ?""",
        (thread_id,),
    ).fetchone()
    runs = [
        {
            "run_id": r[0],
            "ordinal": r[1],
            "provider": r[2],
            "model": r[3],
            "status": r[4],
            "started_at": r[5],
            "completed_at": r[6],
            "duration_sec": r[7],
        }
        for r in cat.execute(
            """select run_id, ordinal, provider, model, status, started_at, completed_at, duration_sec
               from runs where thread_id=? order by ordinal""",
            (thread_id,),
        )
    ]
    messages = [
        {
            "message_id": r[0],
            "run_id": r[1],
            "role": r[2],
            "created_at": r[3],
            "text": r[4],
            "attachment_count": r[5],
        }
        for r in cat.execute(
            """select message_id, run_id, role, created_at, text, attachment_count
               from messages where thread_id=? order by created_at""",
            (thread_id,),
        )
    ]
    actions = []
    if include_tools:
        skip_types = ["user_message", "assistant_message"]
        if not include_reasoning:
            skip_types.append("reasoning")
        placeholders = ",".join("?" for _ in skip_types)
        actions = [
            {
                "item_id": r[0],
                "run_id": r[1],
                "ordinal": r[2],
                "type": r[3],
                "tool_name": r[4],
                "status": r[5],
                "title": r[6],
                "started_at": r[7],
                "duration_sec": r[8],
                "file_path": r[9],
                "input_preview": r[10],
                "output_preview": r[11],
                "summary": r[12],
            }
            for r in cat.execute(
                f"""select item_id, run_id, ordinal, type, tool_name, status, title, started_at,
                           duration_sec, file_path, input_preview, output_preview, summary
                    from actions where thread_id=? and type not in ({placeholders})
                    order by ordinal""",
                (thread_id, *skip_types),
            )
        ]
    subagents = [
        {
            "subagent_id": r[0],
            "child_thread_id": r[1],
            "model": r[2],
            "role": r[3],
            "status": r[4],
            "duration_sec": r[5],
            "title": r[6],
        }
        for r in cat.execute(
            """select subagent_id, child_thread_id, model, role, status, duration_sec, title
               from subagents where parent_thread_id=? order by started_at""",
            (thread_id,),
        )
    ]
    cat.close()
    return {
        "thread": {
            "thread_id": thread_row[0],
            "title": thread_row[1] or "",
            "project": thread_row[2] or "",
            "workspace_root": thread_row[3] or "",
            "provider": thread_row[4] or "",
            "model": thread_row[5] or "",
            "branch": thread_row[6] or "",
            "created_at": thread_row[7] or "",
            "updated_at": thread_row[8] or "",
            "parent_thread_id": thread_row[9] or "",
        },
        "runs": runs,
        "messages": messages,
        "actions": actions,
        "subagents": subagents,
    }


def render_thread_markdown(detail: dict, full: bool = False) -> str:
    t = detail["thread"]
    lines = [
        f"# {t['title'] or t['thread_id']}",
        "",
        f"- **Thread:** `{t['thread_id']}`",
        f"- **Project:** {t['project']} (`{t['workspace_root']}`)",
        f"- **Provider / Model:** `{t['provider']}` / `{t['model']}`",
        f"- **Created / Updated:** `{t['created_at']}` -> `{t['updated_at']}`",
    ]
    if t["parent_thread_id"]:
        lines.append(f"- **Parent Thread:** `{t['parent_thread_id']}`")
    if detail["subagents"]:
        lines.extend(["", "## Subagents"])
        for sub in detail["subagents"]:
            dur = f"{sub['duration_sec']}s" if sub["duration_sec"] is not None else "?"
            lines.append(
                f"- `{sub['child_thread_id'] or sub['subagent_id']}` [{sub['model']}] "
                f"({sub['status']}, {dur}): {sub['title'] or sub['role']}"
            )
    run_map = {r["run_id"]: r for r in detail["runs"]}
    actions_by_run: dict[str, list[dict]] = {}
    for act in detail["actions"]:
        actions_by_run.setdefault(act["run_id"] or "", []).append(act)

    lines.extend(["", "## Timeline"])
    shown_runs: set[str] = set()
    limit = 100000 if full else 1200
    for msg in detail["messages"]:
        rid = msg["run_id"] or ""
        if rid and rid in run_map and rid not in shown_runs:
            shown_runs.add(rid)
            r = run_map[rid]
            lines.append(f"\n### Run #{r['ordinal']} ({r['model'] or r['provider']}, {r['status']})")
        body = msg["text"] or ""
        if len(body) > limit:
            body = body[:limit] + f"\n... [+{len(body) - limit} chars]"
        lines.extend([f"\n**{msg['role'].upper()}** `{msg['created_at']}`", "", body])
        if rid and msg["role"] == "user" and rid in actions_by_run:
            for act in actions_by_run.pop(rid):
                dur = f" {act['duration_sec']}s" if act["duration_sec"] is not None else ""
                lines.append(f"- `{act['type']}` `{act['tool_name']}` ({act['status']}{dur}): {act['summary']}")
                if full and act["input_preview"]:
                    lines.append(f"  - input: `{act['input_preview'][:500]}`")
                if full and act["output_preview"]:
                    lines.append(f"  - output: `{act['output_preview'][:500]}`")
    for rid, remaining in actions_by_run.items():
        if remaining:
            lines.append(f"\n### Additional actions ({rid or 'unassigned'})")
            for act in remaining:
                lines.append(f"- `{act['type']}` `{act['tool_name']}` ({act['status']}): {act['summary']}")
    return "\n".join(lines) + "\n"


def search_archive(
    root: Path,
    query: str,
    kind: str | None = None,
    thread_id: str | None = None,
    tool_name: str | None = None,
    limit: int = 20,
) -> list[dict]:
    cat = require_catalog(root)
    clauses = ["search_fts match ?"]
    extra_params: list = []
    if kind:
        clauses.append("c.kind = ?")
        extra_params.append(kind)
    if thread_id:
        clauses.append("c.thread_id like ?")
        extra_params.append(f"{thread_id}%")
    if tool_name:
        clauses.append("c.tool_name like ?")
        extra_params.append(f"%{tool_name}%")
    extra_params.append(limit)
    sql = f"""select c.seq, c.chunk_id, c.kind, c.thread_id, c.project_title, c.model,
                     c.tool_name, c.status, c.created_at,
                     snippet(search_fts, 6, '[', ']', '...', 24) as hit
              from search_fts
              join memory_chunks c on c.seq = search_fts.rowid
              where {' and '.join(clauses)}
              order by bm25(search_fts)
              limit ?"""
    try:
        rows = cat.execute(sql, [query, *extra_params]).fetchall()
    except sqlite3.OperationalError:
        quoted = '"' + query.replace('"', '""') + '"'
        rows = cat.execute(sql, [quoted, *extra_params]).fetchall()
    finally:
        cat.close()
    return [
        {
            "seq": r[0],
            "chunk_id": r[1],
            "kind": r[2],
            "thread_id": r[3] or "",
            "project": r[4] or "",
            "model": r[5] or "",
            "tool_name": r[6] or "",
            "status": r[7] or "",
            "created_at": r[8] or "",
            "snippet": (r[9] or "").replace("\n", " "),
        }
        for r in rows
    ]


def compute_stats(root: Path, days: int | None = None, top: int = 20) -> dict:
    cat = require_catalog(root)
    cutoff = None
    if days is not None:
        cutoff = (datetime.now(timezone.utc) - timedelta(days=days)).strftime("%Y-%m-%dT%H:%M:%SZ")
    run_where = "where requested_at >= ?" if cutoff else ""
    act_where = "where updated_at >= ?" if cutoff else ""
    run_params = (cutoff,) if cutoff else ()
    act_params = (cutoff,) if cutoff else ()

    totals = {
        name: cat.execute(f"select count(*) from {name}").fetchone()[0]
        for name in ("projects", "threads", "runs", "messages", "actions", "subagents", "memory_chunks")
    }
    by_model = [
        {
            "model": r[0] or "(unknown)",
            "provider": r[1] or "",
            "runs": r[2],
            "failed": r[3],
            "avg_duration_sec": round(r[4], 1) if r[4] is not None else None,
        }
        for r in cat.execute(
            f"""select coalesce(model, provider), provider, count(*),
                       sum(case when status = 'failed' then 1 else 0 end),
                       avg(duration_sec)
                from runs {run_where}
                group by coalesce(model, provider), provider
                order by count(*) desc limit ?""",
            (*run_params, top),
        )
    ]
    by_tool = [
        {
            "type": r[0],
            "tool_name": r[1],
            "count": r[2],
            "failed": r[3],
            "avg_duration_sec": round(r[4], 2) if r[4] is not None else None,
        }
        for r in cat.execute(
            f"""select type, tool_name, count(*),
                       sum(case when status = 'failed' then 1 else 0 end),
                       avg(duration_sec)
                from actions {act_where}
                group by type, tool_name
                order by count(*) desc limit ?""",
            (*act_params, top),
        )
    ]
    by_project = [
        {"project": r[0] or "(no project)", "threads": r[1], "runs": r[2]}
        for r in cat.execute(
            """select p.title, count(distinct t.thread_id), count(r.run_id)
               from threads t
               left join projects p on p.project_id = t.project_id
               left join runs r on r.thread_id = t.thread_id
               group by p.title
               order by count(distinct t.thread_id) desc limit ?""",
            (top,),
        )
    ]
    cat.close()
    return {
        "since": cutoff,
        "totals": totals,
        "by_model": by_model,
        "by_tool": by_tool,
        "by_project": by_project,
    }


def iter_memory_chunks(
    root: Path,
    since_seq: int = 0,
    limit: int = 1000,
    kind: str | None = None,
    thread_id: str | None = None,
    allow_thin: bool = False,
):
    cat = require_catalog(root)
    if not allow_thin:
        thin_row = cat.execute("select value from meta where key='thin_pruned_at'").fetchone()
        if thin_row and thin_row[0]:
            max_row = cat.execute("select value from meta where key='thin_pruned_max_seq'").fetchone()
            if not max_row or not max_row[0]:
                max_row = cat.execute("select value from meta where key='last_exported_chunk_seq'").fetchone()
            pruned_seq = int(max_row[0]) if max_row and max_row[0] else 0
            if since_seq < pruned_seq:
                cat.close()
                raise RuntimeError(
                    f"catalog.sqlite is thin-pruned through seq {pruned_seq} ({thin_row[0]}); "
                    f"pass since_seq >= {pruned_seq} or query the Tabularium memory server"
                )
    clauses = ["seq > ?"]
    params: list = [since_seq]
    if kind:
        clauses.append("kind = ?")
        params.append(kind)
    if thread_id:
        clauses.append("thread_id like ?")
        params.append(f"{thread_id}%")
    params.append(limit)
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
    rows = cat.execute(
        f"select {', '.join(cols)} from memory_chunks where {' and '.join(clauses)} order by seq limit ?",
        params,
    ).fetchall()
    cat.close()
    for row in rows:
        item = dict(zip(cols, row))
        item["file_paths"] = json.loads(item["file_paths"]) if item["file_paths"] else []
        item["redacted"] = bool(item["redacted"])
        yield item


def build_sync_plan(root: Path = ROOT, remote: str = DEFAULT_REMOTE) -> dict:
    remote = (remote or 'remote:tabularium').rstrip('/')
    chunks_count, chunks_size = dir_stats(root / "sync" / "chunks")
    sync_db_count, sync_db_size = dir_stats(root / "sync" / "db")
    packed_count, packed_size = dir_stats(root / "packed")
    local_mutable = {}
    for rel in ("db", "files", "versions"):
        count, size = dir_stats(root / rel)
        local_mutable[rel] = {"files": count, "bytes": size, "mb": round(size / 1e6, 2)}
    for name in ("index.sqlite", "catalog.sqlite"):
        path = root / name
        local_mutable[name] = {
            "files": 1 if path.exists() else 0,
            "bytes": path.stat().st_size if path.exists() else 0,
            "mb": round(path.stat().st_size / 1e6, 2) if path.exists() else 0.0,
        }
    return {
        "root": str(root),
        "cloud_sync_redacted_immutable": {
            "sync/chunks": {"files": chunks_count, "bytes": chunks_size, "mb": round(chunks_size / 1e6, 2)},
        },
        "cloud_sync_raw_private_immutable": {
            "sync/db": {"files": sync_db_count, "bytes": sync_db_size, "mb": round(sync_db_size / 1e6, 2)},
        },
        "cloud_sync_raw_private_mutable": {
            "packed": {"files": packed_count, "bytes": packed_size, "mb": round(packed_size / 1e6, 2)},
        },
        "local_only_mutable": local_mutable,
        "recommended_rclone_commands": {
            "redacted_chunks_for_usa_vps_embeddings": (
                f'rclone copy "{root / "sync" / "chunks"}" {remote}/sync/chunks --immutable'
            ),
            "raw_db_segments_private_or_crypt": (
                f'rclone copy "{root / "sync" / "db"}" {remote}/sync/db --immutable'
            ),
            "raw_packed_files_private_or_crypt": (
                f'rclone copy "{root / "packed"}" {remote}/packed'
            ),
        },
    }
