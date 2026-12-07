"""Distilled thread cards, project passports, error-to-fix index, analytics, and audit."""

import collections
import datetime
import json
import re
import sqlite3
import time

from tabularium.server.store import MESSAGE_KINDS, build_fts_queries

AUTO_PREFIXES = (
    "Delegated task ",
    "The following is a <SYSTEM_MESSAGE>",
    "[System",
    "[cron",
    "[timer",
    "Task id ",
    "Subagent ",
    "Scheduled task",
    "<task-notification>",
    "This session is being continued from a previous conversation",
    "Base directory for this skill:",
    "Use the ",
    "Review the ",
    "Independently review",
)

OWNER_PUSHBACK_RE = re.compile(
    r"\b(не\s+спрашивай|не\s+трогай|не\s+надо|не\s+делай|не\s+удаляй|зачем\s+ты|почему\s+ты|"
    r"ты\s+забыл|я\s+же\s+говорил|я\s+просил|хватит|перестань|стоп|откати|верни|переделай|"
    r"имел\s+в\s*виду|простым\s+языком|сломал|не\s+так)\b",
    re.I,
)

DECISION_RE = re.compile(r"(^|\n)\s*1[\.\)]\s+|\b(утверждаю|подтверждаю|оставляй|удаляй|вливай|запускай|делай)\b", re.I)

OUTCOME_SIGNAL_RE = re.compile(
    r"(Verified:|###\s|Готово|Выложил|Исправлен|Развёрнут|Заверш|Сделано|Проверено|commit\s+[0-9a-f]{7}|\[main\s+[0-9a-f]{7})",
    re.I,
)

ERROR_SIGNATURE_RE = re.compile(
    r"(Hook denied:[^\n]{0,90}|"
    r"ModuleNotFoundError:[^\n]{0,80}|"
    r"ImportError:[^\n]{0,80}|"
    r"SyntaxError:[^\n]{0,80}|"
    r"AssertionError[^\n]{0,80}|"
    r"TimeoutError[^\n]{0,80}|"
    r"PermissionError[^\n]{0,80}|"
    r"FileNotFoundError[^\n]{0,80}|"
    r"HTTP\s+[45]\d\d[^\n]{0,60}|"
    r"Error\s+[45]\d\d[^\n]{0,60}|"
    r"RATE_LIMIT_EXCEEDED[^\n]{0,40}|"
    r"oom-kill[^\n]{0,50}|"
    r"error\[E\d+\]:[^\n]{0,80}|"
    r"command not found[^\n]{0,60}|"
    r"No such file or directory[^\n]{0,60}|"
    r"Usage limit reached|"
    r"Provider error|"
    r"FAILED\s+[^\n]{0,80}|"
    r"Error:\s+[^\n]{0,90})",
    re.I,
)

HEX_OR_NUM_RE = re.compile(r"\b[0-9a-f]{8,}\b")


def ensure_intelligence_schema(con: sqlite3.Connection) -> None:
    con.executescript(
        """
        create table if not exists thread_summaries(
            thread_id text primary key,
            project_title text,
            started_at text,
            updated_at text,
            max_seq int not null,
            turns int not null,
            models text,
            files_touched text,
            goal text,
            outcomes text,
            decisions text,
            errors_count int not null default 0,
            summary_text text not null
        );
        create index if not exists idx_tsum_project on thread_summaries(project_title, updated_at);
        create index if not exists idx_tsum_updated on thread_summaries(updated_at);

        create virtual table if not exists distilled_fts using fts5(
            thread_id unindexed,
            project_title,
            models,
            files_touched,
            summary_text,
            tokenize='unicode61'
        );

        create table if not exists error_fixes(
            fix_id integer primary key autoincrement,
            signature text not null,
            project_title text,
            thread_id text not null,
            error_seq int not null unique,
            fix_seq int,
            created_at text,
            tool_name text,
            error_snippet text not null,
            fix_summary text not null,
            files_changed text
        );
        create index if not exists idx_efix_sig on error_fixes(signature);
        create index if not exists idx_efix_created on error_fixes(created_at);

        create virtual table if not exists error_fixes_fts using fts5(
            error_seq unindexed,
            signature,
            project_title,
            tool_name,
            error_snippet,
            fix_summary,
            files_changed,
            tokenize='unicode61'
        );
        """
    )
    con.commit()


def is_human_prompt(text: str, thread_id: str) -> bool:
    stripped = (text or "").strip()
    if not stripped or thread_id.startswith("thread:delegated-task:"):
        return False
    return not stripped.startswith(AUTO_PREFIXES)


def compact_snippet(text: str, limit: int) -> str:
    cleaned = re.sub(r"\s+", " ", (text or "").strip())
    if len(cleaned) <= limit:
        return cleaned
    return cleaned[:limit].rstrip() + "..."


def normalize_error_signature(text: str) -> str:
    match = ERROR_SIGNATURE_RE.search(text or "")
    if match:
        raw = re.sub(r"\s+", " ", match.group(1).strip())
        return HEX_OR_NUM_RE.sub("<ID>", raw)[:120]
    lines = [line.strip() for line in (text or "").splitlines() if line.strip()]
    for line in reversed(lines):
        if any(tok in line.lower() for tok in ("error", "fail", "exception", "denied", "exit code", "traceback")):
            return HEX_OR_NUM_RE.sub("<ID>", line)[:120]
    return HEX_OR_NUM_RE.sub("<ID>", lines[0])[:120] if lines else "unknown_error"


def is_trivial_grep_exit1(text: str) -> bool:
    raw = text or ""
    if "Exit code 1" not in raw and "exited with code 1" not in raw:
        return False
    inp = raw.split("Output:")[0] if "Output:" in raw else raw
    return any(tok in inp for tok in ("grep ", "rg ", "diff ", "test -")) and "Error" not in raw.split("Output:")[-1][:200]


def parse_iso_ts(value: str | None) -> float | None:
    if not value:
        return None
    try:
        cleaned = value.replace("Z", "+00:00")
        return datetime.datetime.fromisoformat(cleaned).timestamp()
    except ValueError:
        return None


def refresh_intelligence(con: sqlite3.Connection, lock) -> dict:
    with lock:
        ensure_intelligence_schema(con)
        row = con.execute("select value from meta where key='intelligence_max_seq'").fetchone()
        watermark = int(row[0]) if row and row[0] else 0
        latest_row = con.execute("select max(seq) from chunks").fetchone()
        latest_seq = int(latest_row[0] or 0)
        if latest_seq <= watermark:
            return {
                "updated_threads": 0,
                "new_error_fixes": 0,
                "watermark": watermark,
            }

        touched_threads = [
            r[0]
            for r in con.execute(
                "select distinct thread_id from chunks where seq > ? and thread_id is not null and thread_id != ''",
                (watermark,),
            )
        ]

    updated_threads = 0
    new_error_fixes = 0

    for tid in touched_threads:
        with lock:
            rows = con.execute(
                """
                select seq, kind, project_title, model, tool_name, status, file_paths, created_at, text
                from chunks
                where thread_id = ?
                order by created_at, seq
                """,
                (tid,),
            ).fetchall()
        if not rows:
            continue

        project_title = next((r[2] for r in reversed(rows) if r[2]), "") or ""
        started_at = next((r[7] for r in rows if r[7]), "") or ""
        updated_at = next((r[7] for r in reversed(rows) if r[7]), "") or ""
        max_seq = max(int(r[0]) for r in rows)

        models_set: list[str] = []
        files_counter: collections.Counter[str] = collections.Counter()
        user_msgs: list[tuple[int, str]] = []
        asst_msgs: list[tuple[int, str]] = []
        errors_count = 0

        for seq, kind, _, model, tool_name, status, fp_json, _, text in rows:
            if model and model not in models_set:
                models_set.append(model)
            if fp_json:
                try:
                    parsed_fp = json.loads(fp_json)
                    if isinstance(parsed_fp, list):
                        for fp in parsed_fp:
                            if fp:
                                files_counter[str(fp)] += 1
                except (json.JSONDecodeError, TypeError):
                    pass
            if kind == "user_message":
                user_msgs.append((int(seq), text or ""))
            elif kind == "assistant_message":
                asst_msgs.append((int(seq), text or ""))
            if status == "failed" or kind == "error":
                errors_count += 1

        turns = len(user_msgs) + len(asst_msgs)
        human_users = [txt for _, txt in user_msgs if is_human_prompt(txt, tid)]
        goal = compact_snippet(human_users[0] if human_users else (user_msgs[0][1] if user_msgs else ""), 360)

        decision_lines = [compact_snippet(txt, 220) for txt in human_users[1:] if DECISION_RE.search(txt)]
        decisions = " | ".join(decision_lines[-4:])

        signal_outcomes = [compact_snippet(txt, 380) for _, txt in asst_msgs if OUTCOME_SIGNAL_RE.search(txt)]
        if signal_outcomes:
            outcomes = " || ".join(signal_outcomes[-3:])
        elif asst_msgs:
            outcomes = " || ".join(compact_snippet(txt, 360) for _, txt in asst_msgs[-2:])
        else:
            outcomes = ""

        top_files = [fp for fp, _ in files_counter.most_common(15)]
        summary_parts = []
        if goal:
            summary_parts.append(f"Goal: {goal}")
        if decisions:
            summary_parts.append(f"Decisions: {decisions}")
        if outcomes:
            summary_parts.append(f"Outcomes: {outcomes}")
        summary_text = "\n".join(summary_parts) or f"Thread {tid} ({turns} turns)"

        extracted_fixes = []
        for idx, (seq, kind, _, _, tool_name, status, _, created_at, text) in enumerate(rows):
            if not (kind == "error" or (kind == "command_execution" and status == "failed")):
                continue
            if kind == "command_execution" and is_trivial_grep_exit1(text or ""):
                continue
            sig = normalize_error_signature(text or "")
            err_snip = compact_snippet(text or "", 420)
            changed_files: list[str] = []
            fix_summary = ""
            fix_seq = None
            for fwd_seq, fwd_kind, _, _, _, fwd_status, fwd_fp, _, fwd_text in rows[idx + 1 : idx + 26]:
                if fwd_kind == "file_change" and fwd_fp:
                    try:
                        parsed_fwd_fp = json.loads(fwd_fp)
                        if isinstance(parsed_fwd_fp, list):
                            for fp in parsed_fwd_fp:
                                if fp and fp not in changed_files:
                                    changed_files.append(str(fp))
                    except (json.JSONDecodeError, TypeError):
                        pass
                elif fwd_kind == "assistant_message" and len((fwd_text or "").strip()) >= 60:
                    fix_summary = compact_snippet(fwd_text or "", 500)
                    fix_seq = int(fwd_seq)
                    break
            if fix_summary or changed_files:
                if not fix_summary:
                    fix_summary = "Modified files: " + ", ".join(changed_files[:5])
                extracted_fixes.append(
                    (
                        sig,
                        project_title,
                        tid,
                        int(seq),
                        fix_seq,
                        created_at or "",
                        tool_name or kind,
                        err_snip,
                        fix_summary,
                        json.dumps(changed_files[:10], ensure_ascii=False),
                    )
                )

        with lock:
            con.execute(
                """
                insert or replace into thread_summaries(
                    thread_id, project_title, started_at, updated_at, max_seq, turns,
                    models, files_touched, goal, outcomes, decisions, errors_count, summary_text
                ) values(?,?,?,?,?,?,?,?,?,?,?,?,?)
                """,
                (
                    tid,
                    project_title,
                    started_at,
                    updated_at,
                    max_seq,
                    turns,
                    json.dumps(models_set, ensure_ascii=False),
                    json.dumps(top_files, ensure_ascii=False),
                    goal,
                    outcomes,
                    decisions,
                    errors_count,
                    summary_text,
                ),
            )
            con.execute("delete from distilled_fts where thread_id = ?", (tid,))
            con.execute(
                "insert into distilled_fts(thread_id, project_title, models, files_touched, summary_text) values(?,?,?,?,?)",
                (tid, project_title, " ".join(models_set), " ".join(top_files), summary_text),
            )
            for fix_row in extracted_fixes:
                cur = con.execute(
                    """
                    insert or ignore into error_fixes(
                        signature, project_title, thread_id, error_seq, fix_seq,
                        created_at, tool_name, error_snippet, fix_summary, files_changed
                    ) values(?,?,?,?,?,?,?,?,?,?)
                    """,
                    fix_row,
                )
                if cur.rowcount > 0:
                    con.execute(
                        """
                        insert into error_fixes_fts(
                            error_seq, signature, project_title, tool_name,
                            error_snippet, fix_summary, files_changed
                        ) values(?,?,?,?,?,?,?)
                        """,
                        (
                            fix_row[3],
                            fix_row[0],
                            fix_row[1],
                            fix_row[6],
                            fix_row[7],
                            fix_row[8],
                            " ".join(json.loads(fix_row[9])),
                        ),
                    )
                    new_error_fixes += 1
            con.commit()
        updated_threads += 1

    with lock:
        con.execute("insert or replace into meta values('intelligence_max_seq', ?)", (str(latest_seq),))
        con.commit()

    return {
        "updated_threads": updated_threads,
        "new_error_fixes": new_error_fixes,
        "watermark": latest_seq,
    }


def search_distilled(
    con: sqlite3.Connection,
    lock,
    query_text: str,
    limit: int = 8,
    project: str = "",
    since: str = "",
) -> list[dict]:
    now_ts = time.time()
    with lock:
        ensure_intelligence_schema(con)
        clauses: list[str] = []
        params: list = []
        if project:
            clauses.append("instr(py_lower(ts.project_title), ?) > 0")
            params.append(project.lower())
        if since:
            clauses.append("coalesce(ts.updated_at, '') >= ?")
            params.append(since)

        if not query_text.strip():
            where = ("where " + " and ".join(clauses)) if clauses else ""
            rows = con.execute(
                f"""
                select ts.thread_id, ts.project_title, ts.started_at, ts.updated_at, ts.turns,
                       ts.models, ts.files_touched, ts.goal, ts.outcomes, ts.decisions, ts.errors_count
                from thread_summaries ts
                {where}
                order by ts.updated_at desc
                limit ?
                """,
                [*params, limit],
            ).fetchall()
            ranked = [(1.0, row) for row in rows]
        else:
            queries = build_fts_queries(query_text)
            extra = (" and " + " and ".join(clauses)) if clauses else ""
            sql = (
                "select ts.thread_id, ts.project_title, ts.started_at, ts.updated_at, ts.turns, "
                "ts.models, ts.files_touched, ts.goal, ts.outcomes, ts.decisions, ts.errors_count, bm25(distilled_fts) "
                "from distilled_fts "
                "join thread_summaries ts on ts.thread_id = distilled_fts.thread_id "
                f"where distilled_fts match ?{extra} "
                "order by bm25(distilled_fts) limit ?"
            )
            seen: dict[str, tuple[float, tuple]] = {}
            for tier_idx, expr in enumerate(queries):
                try:
                    hits = con.execute(sql, [expr, *params, max(limit * 6, 40)]).fetchall()
                except sqlite3.OperationalError:
                    continue
                for rank, full_row in enumerate(hits, start=1):
                    tid = full_row[0]
                    if tid in seen:
                        continue
                    row_data = full_row[:-1]
                    updated_ts = parse_iso_ts(row_data[3])
                    age_days = max(0.0, (now_ts - updated_ts) / 86400.0) if updated_ts else 30.0
                    recency = 1.0 / (1.0 + age_days / 14.0)
                    tier_boost = 1.25 if tier_idx == 0 and len(queries) > 1 else 1.0
                    score = round((tier_boost / (20.0 + rank)) * (0.65 + 0.35 * recency), 6)
                    seen[tid] = (score, row_data)
            ranked = sorted(seen.values(), key=lambda pair: -pair[0])[:limit]

    out = []
    for score, row in ranked:
        out.append(
            {
                "score": score,
                "thread_id": row[0],
                "project": row[1] or "",
                "started_at": (row[2] or "")[:16],
                "updated_at": (row[3] or "")[:16],
                "turns": row[4],
                "models": json.loads(row[5]) if row[5] else [],
                "files": (json.loads(row[6]) if row[6] else [])[:6],
                "goal": row[7] or "",
                "outcomes": row[8] or "",
                "decisions": row[9] or "",
                "errors_count": row[10],
            }
        )
    return out


def get_project_passports(con: sqlite3.Connection, lock, limit_outcomes: int = 4) -> list[dict]:
    cutoff_7d = (datetime.datetime.now(datetime.timezone.utc) - datetime.timedelta(days=7)).strftime("%Y-%m-%dT%H:%M:%SZ")
    with lock:
        ensure_intelligence_schema(con)
        rows = con.execute(
            """
            select thread_id, coalesce(nullif(project_title, ''), 'No project'), updated_at,
                   turns, models, files_touched, goal, outcomes, errors_count
            from thread_summaries
            order by updated_at desc
            """
        ).fetchall()

    by_proj: dict[str, dict] = {}
    for tid, proj, updated_at, turns, models_json, files_json, goal, outcomes, err_cnt in rows:
        entry = by_proj.setdefault(
            proj,
            {
                "project": proj,
                "threads": 0,
                "active_7d": 0,
                "turns": 0,
                "errors": 0,
                "last_activity": updated_at or "",
                "models": collections.Counter(),
                "files": collections.Counter(),
                "recent_threads": [],
            },
        )
        entry["threads"] += 1
        entry["turns"] += int(turns or 0)
        entry["errors"] += int(err_cnt or 0)
        if (updated_at or "") >= cutoff_7d:
            entry["active_7d"] += 1
        if (updated_at or "") > entry["last_activity"]:
            entry["last_activity"] = updated_at or ""
        for m in json.loads(models_json or "[]"):
            entry["models"][m] += 1
        for fp in json.loads(files_json or "[]"):
            entry["files"][fp] += 1
        if len(entry["recent_threads"]) < limit_outcomes and not tid.startswith("thread:delegated-task:") and (goal or outcomes):
            entry["recent_threads"].append(
                {
                    "thread_id": tid,
                    "updated_at": (updated_at or "")[:16],
                    "goal": compact_snippet(goal or "", 180),
                    "outcomes": compact_snippet(outcomes or "", 260),
                }
            )

    passports = []
    for entry in sorted(by_proj.values(), key=lambda x: (-x["active_7d"], -x["turns"])):
        passports.append(
            {
                "project": entry["project"],
                "threads": entry["threads"],
                "active_7d": entry["active_7d"],
                "turns": entry["turns"],
                "errors": entry["errors"],
                "last_activity": entry["last_activity"][:16],
                "top_models": [m for m, _ in entry["models"].most_common(4)],
                "top_files": [fp for fp, _ in entry["files"].most_common(6)],
                "recent_threads": entry["recent_threads"],
            }
        )
    return passports


def search_error_fixes(
    con: sqlite3.Connection,
    lock,
    query_text: str,
    limit: int = 6,
    project: str = "",
) -> list[dict]:
    with lock:
        ensure_intelligence_schema(con)
        clauses: list[str] = []
        params: list = []
        if project:
            clauses.append("instr(py_lower(ef.project_title), ?) > 0")
            params.append(project.lower())

        if not query_text.strip():
            where = ("where " + " and ".join(clauses)) if clauses else ""
            rows = con.execute(
                f"""
                select ef.signature, ef.project_title, ef.thread_id, ef.created_at,
                       ef.tool_name, ef.error_snippet, ef.fix_summary, ef.files_changed
                from error_fixes ef
                {where}
                order by ef.created_at desc
                limit ?
                """,
                [*params, limit],
            ).fetchall()
        else:
            queries = build_fts_queries(query_text)
            extra = (" and " + " and ".join(clauses)) if clauses else ""
            sql = (
                "select ef.signature, ef.project_title, ef.thread_id, ef.created_at, "
                "ef.tool_name, ef.error_snippet, ef.fix_summary, ef.files_changed "
                "from error_fixes_fts "
                "join error_fixes ef on ef.error_seq = error_fixes_fts.error_seq "
                f"where error_fixes_fts match ?{extra} "
                "order by bm25(error_fixes_fts) limit ?"
            )
            rows = []
            seen_sigs: set[tuple[str, str]] = set()
            for expr in queries:
                try:
                    hits = con.execute(sql, [expr, *params, max(limit * 4, 24)]).fetchall()
                except sqlite3.OperationalError:
                    continue
                for h in hits:
                    dedup_key = (h[0], h[2])
                    if dedup_key not in seen_sigs:
                        seen_sigs.add(dedup_key)
                        rows.append(h)
                        if len(rows) >= limit:
                            break
                if len(rows) >= limit:
                    break

    return [
        {
            "signature": r[0],
            "project": r[1] or "",
            "thread_id": r[2],
            "date": (r[3] or "")[:16],
            "tool": r[4] or "",
            "error": r[5],
            "fix": r[6],
            "files": json.loads(r[7]) if r[7] else [],
        }
        for r in rows[:limit]
    ]


def _open_readonly_snapshot(con: sqlite3.Connection, lock) -> tuple[sqlite3.Connection, bool]:
    with lock:
        rows = con.execute("pragma database_list").fetchall()
    db_file = next((r[2] for r in rows if r[1] == "main" and r[2]), "")
    if db_file and db_file != ":memory:":
        ro = sqlite3.connect(f"file:{db_file}?mode=ro", uri=True, timeout=30)
        ro.create_function("py_lower", 1, lambda val: (val or "").lower())
        return ro, True
    return con, False


def compute_model_analytics(con: sqlite3.Connection, lock, days: int = 30) -> dict:
    cutoff = (datetime.datetime.now(datetime.timezone.utc) - datetime.timedelta(days=max(1, days))).strftime(
        "%Y-%m-%dT%H:%M:%SZ"
    )
    reader, owned = _open_readonly_snapshot(con, lock)
    pushbacks_by_key: collections.Counter[tuple[str, str]] = collections.Counter()
    owner_turns_by_key: collections.Counter[tuple[str, str]] = collections.Counter()
    last_asst_key_by_thread: dict[str, tuple[str, str]] = {}

    def _run_queries(cur_con: sqlite3.Connection):
        m_rows = cur_con.execute(
            """
            select coalesce(provider, '?'), coalesce(model, '?'),
                   count(distinct run_id) as runs,
                   count(distinct thread_id) as threads,
                   sum(case when kind='assistant_message' then 1 else 0 end) as asst_turns,
                   sum(case when kind not in ('user_message','assistant_message','error') then 1 else 0 end) as tool_calls,
                   sum(case when kind not in ('user_message','assistant_message','error') and status='failed' then 1 else 0 end) as tool_fails,
                   sum(case when kind='error' then 1 else 0 end) as sys_errors
            from chunks
            where coalesce(created_at, '') >= ?
            group by coalesce(provider, '?'), coalesce(model, '?')
            order by runs desc
            """,
            (cutoff,),
        ).fetchall()

        p_rows = cur_con.execute(
            """
            select coalesce(nullif(project_title, ''), 'No project'), coalesce(model, '?'),
                   count(distinct run_id) as runs,
                   sum(case when kind not in ('user_message','assistant_message','error') then 1 else 0 end) as tool_calls,
                   sum(case when kind not in ('user_message','assistant_message','error') and status='failed' then 1 else 0 end) as tool_fails
            from chunks
            where coalesce(created_at, '') >= ?
            group by coalesce(nullif(project_title, ''), 'No project'), coalesce(model, '?')
            having runs >= 3
            order by runs desc
            limit 40
            """,
            (cutoff,),
        ).fetchall()

        for tid, kind, prov, model, text_len, text_head in cur_con.execute(
            """
            select thread_id, kind, coalesce(provider, '?'), coalesce(model, '?'),
                   length(coalesce(text, '')), substr(coalesce(text, ''), 1, 2000)
            from chunks
            where coalesce(created_at, '') >= ?
              and kind in ('user_message', 'assistant_message')
              and coalesce(parent_thread_id, '') = ''
              and thread_id not like 'thread:delegated-task:%'
            order by thread_id, created_at, seq
            """,
            (cutoff,),
        ):
            if kind == "assistant_message":
                last_asst_key_by_thread[tid] = (prov, model)
            elif kind == "user_message" and is_human_prompt(text_head or "", tid):
                prev_key = last_asst_key_by_thread.get(tid)
                if prev_key:
                    owner_turns_by_key[prev_key] += 1
                    if (text_len or 0) < 2000 and OWNER_PUSHBACK_RE.search(text_head or ""):
                        pushbacks_by_key[prev_key] += 1
        return m_rows, p_rows

    try:
        if owned:
            model_rows, proj_rows = _run_queries(reader)
        else:
            with lock:
                model_rows, proj_rows = _run_queries(reader)
    finally:
        if owned:
            reader.close()

    models = []
    for prov, model, runs, threads, asst_turns, tool_calls, tool_fails, sys_errors in model_rows:
        if runs < 1:
            continue
        fail_pct = round(100.0 * tool_fails / tool_calls, 2) if tool_calls else 0.0
        o_turns = owner_turns_by_key.get((prov, model), 0)
        p_cnt = pushbacks_by_key.get((prov, model), 0)
        push_pct = round(100.0 * p_cnt / o_turns, 1) if o_turns else 0.0
        models.append(
            {
                "provider": prov,
                "model": model,
                "runs": runs,
                "threads": threads,
                "assistant_turns": asst_turns,
                "tool_calls": tool_calls,
                "tool_failures": tool_fails,
                "tool_fail_pct": fail_pct,
                "system_errors": sys_errors,
                "owner_followups": o_turns,
                "owner_pushbacks": p_cnt,
                "pushback_pct": push_pct,
            }
        )

    by_project = [
        {
            "project": proj,
            "model": model,
            "runs": runs,
            "tool_calls": tc,
            "tool_failures": tf,
            "tool_fail_pct": round(100.0 * tf / tc, 2) if tc else 0.0,
        }
        for proj, model, runs, tc, tf in proj_rows
    ]

    return {
        "window_days": days,
        "since": cutoff,
        "models": models,
        "by_project": by_project,
    }


def compute_weekly_audit(con: sqlite3.Connection, lock, days: int = 7) -> dict:
    now_dt = datetime.datetime.now(datetime.timezone.utc)
    cutoff = (now_dt - datetime.timedelta(days=max(1, days))).strftime("%Y-%m-%dT%H:%M:%SZ")
    reader, owned = _open_readonly_snapshot(con, lock)

    chrome_total = 0
    chrome_missing_flag = 0
    chrome_violators: collections.Counter[str] = collections.Counter()
    pkill_count = 0
    pkill_violators: collections.Counter[str] = collections.Counter()
    sleep_count = 0
    py_import_err = 0
    sig_counter: collections.Counter[str] = collections.Counter()
    web_fetch_blocked = 0
    bg_wait_fails = 0
    delegate_fails = 0

    def _run_audit(cur_con: sqlite3.Connection):
        nonlocal chrome_total, chrome_missing_flag, pkill_count, sleep_count, py_import_err
        nonlocal web_fetch_blocked, bg_wait_fails, delegate_fails
        tot_chunks = cur_con.execute(
            "select count(*) from chunks where coalesce(created_at, '') >= ?", (cutoff,)
        ).fetchone()[0]
        f_tools = cur_con.execute(
            """
            select coalesce(tool_name, kind), count(*) as total,
                   sum(case when status='failed' or kind='error' then 1 else 0 end) as fails
            from chunks
            where coalesce(created_at, '') >= ?
              and kind not in ('user_message', 'assistant_message')
            group by coalesce(tool_name, kind)
            having fails > 0
            order by fails desc
            limit 12
            """,
            (cutoff,),
        ).fetchall()

        for model, status, text_head in cur_con.execute(
            """
            select coalesce(model, '?'), status, substr(coalesce(text, ''), 1, 2000)
            from chunks
            where coalesce(created_at, '') >= ?
              and kind = 'command_execution'
            """,
            (cutoff,),
        ):
            raw = text_head or ""
            inp = raw.split("Output:")[0] if "Output:" in raw else raw
            cmd_body = inp.split("Input:", 1)[1].strip() if "Input:" in inp else inp
            if (
                any(tok in cmd_body for tok in ("Google Chrome", "chrome-headless", "chromium"))
                and any(k in cmd_body for k in ("--headless", "--screenshot", "--dump-dom", "playwright", "puppeteer"))
                and not re.search(r"\b(playwright|brew|pip|npm)\s+install\b", cmd_body)
            ):
                chrome_total += 1
                if "use-mock-keychain" not in cmd_body:
                    chrome_missing_flag += 1
                    chrome_violators[model] += 1
            if re.search(r"(?:^|[;&|\n]\s*)(?:sudo\s+)?(pkill|killall)\s+", cmd_body):
                pkill_count += 1
                pkill_violators[model] += 1
            if re.search(r"(?:^|[;&|\n]\s*)sleep\s+\d", cmd_body):
                sleep_count += 1
            if status == "failed" and ("ModuleNotFoundError" in raw or "ImportError" in raw):
                py_import_err += 1

        for tool_name, text_head in cur_con.execute(
            """
            select coalesce(tool_name, kind), substr(coalesce(text, ''), 1, 2000)
            from chunks
            where coalesce(created_at, '') >= ?
              and (kind = 'error' or status = 'failed')
            """,
            (cutoff,),
        ):
            raw = text_head or ""
            if tool_name == "web_fetch" and "context-mode" in raw:
                web_fetch_blocked += 1
            elif tool_name == "mcp__t3-code__background_wait":
                bg_wait_fails += 1
            elif tool_name in ("t3-code.delegate_task", "mcp__t3-code__delegate_task"):
                delegate_fails += 1
            if not is_trivial_grep_exit1(raw):
                sig_counter[normalize_error_signature(raw)] += 1
        return tot_chunks, f_tools

    try:
        if owned:
            total_chunks, failing_tools = _run_audit(reader)
        else:
            with lock:
                total_chunks, failing_tools = _run_audit(reader)
    finally:
        if owned:
            reader.close()

    alerts = []
    if chrome_missing_flag:
        alerts.append(f"Chrome launched without --use-mock-keychain {chrome_missing_flag}/{chrome_total} times")
    if pkill_count:
        alerts.append(f"pkill/killall invoked {pkill_count} times (broad process kill)")
    if web_fetch_blocked:
        alerts.append(f"web_fetch blocked by context-mode hook {web_fetch_blocked} times")
    if bg_wait_fails >= 5:
        alerts.append(f"background_wait failed {bg_wait_fails} times")
    if delegate_fails >= 5:
        alerts.append(f"delegate_task failed {delegate_fails} times")

    analytics = compute_model_analytics(con, lock, days=days)

    return {
        "generated_at": now_dt.strftime("%Y-%m-%dT%H:%M:%SZ"),
        "window_days": days,
        "since": cutoff,
        "chunks_in_window": total_chunks,
        "compliance": {
            "chrome_launches": chrome_total,
            "chrome_missing_keychain_flag": chrome_missing_flag,
            "chrome_violators": dict(chrome_violators.most_common(5)),
            "pkill_or_killall": pkill_count,
            "pkill_violators": dict(pkill_violators.most_common(5)),
            "shell_sleep_cmds": sleep_count,
            "web_fetch_hook_blocks": web_fetch_blocked,
            "background_wait_failures": bg_wait_fails,
            "delegate_task_failures": delegate_fails,
            "python_import_failures": py_import_err,
        },
        "top_failing_tools": [
            {"tool": t, "total": tot, "failures": f, "fail_pct": round(100.0 * f / tot, 1) if tot else 0.0}
            for t, tot, f in failing_tools
        ],
        "top_error_signatures": [{"signature": sig, "count": cnt} for sig, cnt in sig_counter.most_common(12)],
        "models": analytics["models"],
        "alerts": alerts,
    }


def format_audit_markdown(audit: dict) -> str:
    c = audit["compliance"]
    lines = [
        f"# Tabularium Weekly Audit ({audit['generated_at']}, last {audit['window_days']}d)",
        "",
        f"- Chunks analyzed: `{audit['chunks_in_window']}` (since `{audit['since']}`)",
        f"- Chrome without `--use-mock-keychain`: `{c['chrome_missing_keychain_flag']}/{c['chrome_launches']}`",
        f"- `pkill`/`killall` invocations: `{c['pkill_or_killall']}`",
        f"- `web_fetch` hook blocks: `{c['web_fetch_hook_blocks']}`",
        f"- `background_wait` failures: `{c['background_wait_failures']}`",
        f"- `delegate_task` failures: `{c['delegate_task_failures']}`",
        f"- Shell `sleep` commands: `{c['shell_sleep_cmds']}`",
        f"- Python import failures: `{c['python_import_failures']}`",
    ]
    if audit["alerts"]:
        lines.append("\n## Alerts")
        for alert in audit["alerts"]:
            lines.append(f"- {alert}")
    if audit["top_error_signatures"]:
        lines.append("\n## Top Error Signatures")
        for item in audit["top_error_signatures"][:8]:
            lines.append(f"- `{item['count']}x` {item['signature']}")
    return "\n".join(lines) + "\n"
