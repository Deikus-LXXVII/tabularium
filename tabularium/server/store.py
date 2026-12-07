"""Hybrid vector (USearch HNSW) + SQLite FTS5 store with RRF fusion."""

import json
import os
import re
import sqlite3
import threading
import time
from pathlib import Path

import numpy as np
from usearch.index import Index

FTS_STOP_WORDS = frozenset(
    {
        "a",
        "an",
        "and",
        "are",
        "as",
        "at",
        "be",
        "by",
        "for",
        "from",
        "how",
        "in",
        "is",
        "it",
        "of",
        "on",
        "or",
        "that",
        "the",
        "this",
        "to",
        "was",
        "what",
        "when",
        "where",
        "which",
        "who",
        "why",
        "with",
        "без",
        "бы",
        "был",
        "была",
        "были",
        "было",
        "в",
        "во",
        "все",
        "где",
        "да",
        "для",
        "до",
        "его",
        "ее",
        "если",
        "есть",
        "же",
        "за",
        "и",
        "из",
        "или",
        "их",
        "к",
        "как",
        "ко",
        "когда",
        "ли",
        "мы",
        "на",
        "не",
        "но",
        "о",
        "об",
        "он",
        "она",
        "они",
        "от",
        "по",
        "под",
        "почему",
        "при",
        "про",
        "с",
        "со",
        "так",
        "там",
        "теперь",
        "то",
        "только",
        "тут",
        "у",
        "уже",
        "через",
        "что",
        "чтобы",
        "эта",
        "эти",
        "это",
        "этот",
    }
)

FTS_TOKEN_RE = re.compile(r"[\w./:-]+", re.UNICODE)

MESSAGE_KINDS = ("assistant_message", "user_message", "handoff", "compaction")

KIND_WEIGHTS = {
    "assistant_message": 1.35,
    "handoff": 1.30,
    "compaction": 1.25,
    "error": 1.25,
    "user_message": 1.20,
    "file_change": 0.95,
    "subagent": 0.95,
    "command_execution": 0.85,
    "web_search": 0.85,
    "dynamic_tool": 0.70,
    "file_search": 0.65,
    "todo_list": 0.60,
}

NOISY_TOOL_NAMES = frozenset({"ToolSearch", "update_steps", "manage_task"})


def extract_fts_tokens(query_text: str) -> list[str]:
    seen: set[str] = set()
    tokens: list[str] = []
    for raw in FTS_TOKEN_RE.findall(query_text):
        cleaned = raw.strip(".:/-_")
        if len(cleaned) < 2:
            continue
        lower = cleaned.lower()
        if lower in FTS_STOP_WORDS or lower in seen:
            continue
        seen.add(lower)
        tokens.append(cleaned)
    return tokens


def is_specific_token(token: str) -> bool:
    if any(ch in token for ch in "-_/.:"):
        return True
    if any(ch.isdigit() for ch in token):
        return True
    if any(ch.isupper() for ch in token[1:]):
        return True
    return token.isascii() and len(token) >= 4


def quote_fts_token(token: str) -> str:
    return '"' + token.replace('"', '""') + '"'


def build_fts_queries(query_text: str) -> list[str]:
    tokens = extract_fts_tokens(query_text)
    if not tokens:
        stripped = query_text.strip()
        return [quote_fts_token(stripped)] if stripped else []
    queries: list[str] = []
    specific = [tok for tok in tokens if is_specific_token(tok)]
    if len(tokens) <= 4:
        queries.append(" AND ".join(quote_fts_token(tok) for tok in tokens))
    elif 2 <= len(specific) <= 5:
        queries.append(" AND ".join(quote_fts_token(tok) for tok in specific))
    broad_tokens = specific[:6] + [tok for tok in tokens if tok not in specific][:6]
    broad = " OR ".join(quote_fts_token(tok) for tok in broad_tokens[:12])
    if broad not in queries:
        queries.append(broad)
    return queries


def chunk_rank_multiplier(chunk: dict, explicit_kind: bool) -> float:
    if explicit_kind:
        return 1.0
    mult = KIND_WEIGHTS.get(chunk.get("kind") or "", 1.0)
    tool_name = chunk.get("tool_name") or ""
    text = chunk.get("text") or ""
    if tool_name in NOISY_TOOL_NAMES:
        mult *= 0.45
    elif tool_name == "t3-code.delegate_task" and '"childThreadId"' in text and '"status":"starting"' in text:
        mult *= 0.45
    elif text.startswith("[command_execution] (completed): Workspace ready"):
        mult *= 0.35
    return mult


class MemoryStore:
    def __init__(self, db_path: Path, index_path: Path, vector_dim: int = 512):
        self.db_path = db_path
        self.index_path = index_path
        self.vector_dim = vector_dim
        self.db_path.parent.mkdir(parents=True, exist_ok=True)
        self._lock = threading.RLock()
        self._con = self._open_db()
        self._index = self._load_or_create_index()

    def _open_db(self) -> sqlite3.Connection:
        con = sqlite3.connect(self.db_path, timeout=30, check_same_thread=False)
        con.create_function("py_lower", 1, lambda val: (val or "").lower())
        con.execute("pragma journal_mode=WAL")
        con.execute("pragma synchronous=NORMAL")
        con.executescript(
            """
            create table if not exists meta(
                key text primary key,
                value text
            );
            create table if not exists chunks(
                seq integer primary key,
                chunk_id text unique not null,
                content_sha256 text not null,
                generation text not null,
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
                raw_ref text,
                text text not null
            );
            create index if not exists idx_mem_chunks_thread on chunks(thread_id, created_at);
            create index if not exists idx_mem_chunks_project on chunks(project_title);
            create index if not exists idx_mem_chunks_kind on chunks(kind);
            create index if not exists idx_mem_chunks_model on chunks(model);
            create index if not exists idx_mem_chunks_created on chunks(created_at);

            create table if not exists tombstones(
                chunk_id text primary key,
                deleted_seq int not null,
                deleted_at text not null
            );

            create table if not exists ingested_files(
                relpath text primary key,
                generation text not null,
                lines_done int not null default 0,
                completed int not null default 0,
                updated_at text not null
            );

            create virtual table if not exists memory_fts using fts5(
                chunk_id unindexed,
                kind unindexed,
                thread_id unindexed,
                project_title,
                tool_name,
                file_paths,
                text,
                tokenize='unicode61'
            );
            """
        )
        from tabularium.server import intelligence

        intelligence.ensure_intelligence_schema(con)
        con.commit()
        return con

    def _load_or_create_index(self) -> Index:
        idx = Index(ndim=self.vector_dim, metric="cos", dtype="f16")
        if self.index_path.exists():
            idx.load(str(self.index_path))
        return idx

    def close(self) -> None:
        with self._lock:
            self.save_vectors()
            self._con.close()

    def get_meta(self, key: str) -> str | None:
        with self._lock:
            row = self._con.execute("select value from meta where key=?", (key,)).fetchone()
            return row[0] if row else None

    def set_meta(self, key: str, value: str) -> None:
        with self._lock:
            self._con.execute("insert or replace into meta values(?,?)", (key, value))
            self._con.commit()

    def ensure_generation(self, generation: str) -> bool:
        with self._lock:
            current = self.get_meta("active_generation")
            if current == generation:
                return True
            if current is not None and current < generation:
                from tabularium.server import intelligence

                intelligence.ensure_intelligence_schema(self._con)
                self._con.executescript(
                    """
                    delete from chunks;
                    delete from tombstones;
                    delete from ingested_files;
                    delete from memory_fts;
                    delete from thread_summaries;
                    delete from distilled_fts;
                    delete from error_fixes;
                    delete from error_fixes_fts;
                    delete from meta where key='intelligence_max_seq';
                    """
                )
                self._index = Index(ndim=self.vector_dim, metric="cos", dtype="f16")
                self.save_vectors()
            elif current is not None and current > generation:
                return False
            self._con.execute("insert or replace into meta values('active_generation', ?)", (generation,))
            self._con.commit()
            return True

    def get_file_progress(self, relpath: str) -> tuple[int, bool]:
        with self._lock:
            row = self._con.execute(
                "select lines_done, completed from ingested_files where relpath=?",
                (relpath,),
            ).fetchone()
            if not row:
                return 0, False
            return int(row[0]), bool(row[1])

    def set_file_progress(self, relpath: str, generation: str, lines_done: int, completed: bool) -> None:
        now = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
        with self._lock:
            self._con.execute(
                "insert or replace into ingested_files values(?,?,?,?,?)",
                (relpath, generation, lines_done, 1 if completed else 0, now),
            )
            self._con.commit()

    def upsert_batch(self, records: list[dict], vectors: np.ndarray) -> int:
        if not records:
            return 0
        applied = 0
        with self._lock:
            for rec, vec in zip(records, vectors):
                seq = int(rec["seq"])
                chunk_id = rec["chunk_id"]
                tomb = self._con.execute(
                    "select deleted_seq from tombstones where chunk_id=?",
                    (chunk_id,),
                ).fetchone()
                if tomb and int(tomb[0]) >= seq:
                    continue
                existing = self._con.execute(
                    "select seq from chunks where chunk_id=?",
                    (chunk_id,),
                ).fetchone()
                if existing:
                    old_seq = int(existing[0])
                    if old_seq > seq:
                        continue
                    if old_seq == seq:
                        if seq not in self._index:
                            self._index.add(seq, np.asarray(vec, dtype=np.float32))
                            applied += 1
                        continue
                    self._con.execute("delete from chunks where seq=?", (old_seq,))
                    self._con.execute("delete from memory_fts where rowid=?", (old_seq,))
                    if old_seq in self._index:
                        self._index.remove(old_seq)

                file_paths = rec.get("file_paths") or []
                file_paths_json = json.dumps(file_paths, ensure_ascii=False)
                file_paths_text = " ".join(file_paths)
                self._con.execute(
                    """insert or replace into chunks(
                           seq, chunk_id, content_sha256, generation, kind, thread_id, parent_thread_id,
                           project_id, project_title, workspace_root, run_id, item_id, provider, model,
                           tool_name, status, file_paths, created_at, updated_at, token_estimate, raw_ref, text
                       ) values(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)""",
                    (
                        seq,
                        chunk_id,
                        rec.get("content_sha256") or "",
                        rec.get("generation") or "",
                        rec.get("kind") or "unknown",
                        rec.get("thread_id"),
                        rec.get("parent_thread_id"),
                        rec.get("project_id"),
                        rec.get("project_title"),
                        rec.get("workspace_root"),
                        rec.get("run_id"),
                        rec.get("item_id"),
                        rec.get("provider"),
                        rec.get("model"),
                        rec.get("tool_name"),
                        rec.get("status"),
                        file_paths_json,
                        rec.get("created_at"),
                        rec.get("updated_at"),
                        rec.get("token_estimate"),
                        rec.get("raw_ref"),
                        rec.get("text") or "",
                    ),
                )
                self._con.execute("delete from memory_fts where rowid=?", (seq,))
                self._con.execute(
                    """insert into memory_fts(rowid, chunk_id, kind, thread_id, project_title, tool_name, file_paths, text)
                       values(?,?,?,?,?,?,?,?)""",
                    (
                        seq,
                        chunk_id,
                        rec.get("kind") or "unknown",
                        rec.get("thread_id") or "",
                        rec.get("project_title") or "",
                        rec.get("tool_name") or "",
                        file_paths_text,
                        rec.get("text") or "",
                    ),
                )
                if seq in self._index:
                    self._index.remove(seq)
                self._index.add(seq, np.asarray(vec, dtype=np.float32))
                applied += 1
            self._con.commit()
        return applied

    def apply_tombstones(self, records: list[dict]) -> int:
        if not records:
            return 0
        removed = 0
        with self._lock:
            for rec in records:
                chunk_id = rec["chunk_id"]
                deleted_seq = int(rec.get("deleted_seq") or 0)
                deleted_at = rec.get("deleted_at") or ""
                prev_tomb = self._con.execute(
                    "select deleted_seq from tombstones where chunk_id=?",
                    (chunk_id,),
                ).fetchone()
                if prev_tomb is None or deleted_seq > int(prev_tomb[0]):
                    self._con.execute(
                        "insert or replace into tombstones values(?,?,?)",
                        (chunk_id, deleted_seq, deleted_at),
                    )
                existing = self._con.execute(
                    "select seq from chunks where chunk_id=?",
                    (chunk_id,),
                ).fetchone()
                if existing:
                    cur_seq = int(existing[0])
                    if deleted_seq == 0 or cur_seq <= deleted_seq:
                        self._con.execute("delete from chunks where seq=?", (cur_seq,))
                        self._con.execute("delete from memory_fts where rowid=?", (cur_seq,))
                        if cur_seq in self._index:
                            self._index.remove(cur_seq)
                        removed += 1
            self._con.commit()
        return removed

    def missing_vector_records(self, limit: int = 500) -> list[dict]:
        cols = ("seq", "chunk_id", "project_title", "kind", "tool_name", "model", "text")
        with self._lock:
            seqs = [int(row[0]) for row in self._con.execute("select seq from chunks order by seq")]
            if not seqs:
                return []
            present = np.atleast_1d(self._index.contains(np.asarray(seqs, dtype=np.uint64)))
            missing_seqs = [seq for seq, ok in zip(seqs, present) if not ok][:limit]
            if not missing_seqs:
                return []
            placeholders = ",".join("?" for _ in missing_seqs)
            rows = self._con.execute(
                f"select {', '.join(cols)} from chunks where seq in ({placeholders}) order by seq",
                missing_seqs,
            ).fetchall()
        return [dict(zip(cols, row)) for row in rows]

    def add_vectors_only(self, seqs: list[int], vectors: np.ndarray) -> int:
        added = 0
        with self._lock:
            for seq, vec in zip(seqs, vectors):
                if seq not in self._index:
                    self._index.add(int(seq), np.asarray(vec, dtype=np.float32))
                    added += 1
        return added

    def save_vectors(self) -> None:
        with self._lock:
            tmp = self.index_path.with_suffix(".usearch.tmp")
            self._index.save(str(tmp))
            with open(tmp, "rb") as handle:
                os.fsync(handle.fileno())
            os.replace(tmp, self.index_path)

    def _matches_filters(self, row: dict, filters: dict) -> bool:
        if filters.get("messages_only") and row.get("kind") not in MESSAGE_KINDS:
            return False
        if filters.get("project") and filters["project"].lower() not in (row.get("project_title") or "").lower():
            return False
        if filters.get("model") and filters["model"].lower() not in (row.get("model") or "").lower():
            return False
        if filters.get("provider") and filters["provider"].lower() not in (row.get("provider") or "").lower():
            return False
        if filters.get("kind") and row.get("kind") != filters["kind"]:
            return False
        if filters.get("tool_name") and filters["tool_name"].lower() not in (row.get("tool_name") or "").lower():
            return False
        if filters.get("thread_id") and not (row.get("thread_id") or "").startswith(filters["thread_id"]):
            return False
        created = row.get("created_at") or ""
        if filters.get("since") and created < filters["since"]:
            return False
        if filters.get("until") and created > filters["until"]:
            return False
        return True

    @staticmethod
    def _escape_like(value: str) -> str:
        return value.replace("\\", "\\\\").replace("%", "\\%").replace("_", "\\_")

    def _build_sql_filter_clauses(self, filters: dict, alias: str = "c") -> tuple[list[str], list]:
        clauses: list[str] = []
        params: list = []
        if filters.get("messages_only"):
            placeholders = ",".join("?" for _ in MESSAGE_KINDS)
            clauses.append(f"{alias}.kind in ({placeholders})")
            params.extend(MESSAGE_KINDS)
        if filters.get("kind"):
            clauses.append(f"{alias}.kind = ?")
            params.append(filters["kind"])
        if filters.get("project"):
            clauses.append(f"instr(py_lower({alias}.project_title), ?) > 0")
            params.append(filters["project"].lower())
        if filters.get("model"):
            clauses.append(f"instr(py_lower({alias}.model), ?) > 0")
            params.append(filters["model"].lower())
        if filters.get("provider"):
            clauses.append(f"instr(py_lower({alias}.provider), ?) > 0")
            params.append(filters["provider"].lower())
        if filters.get("tool_name"):
            clauses.append(f"instr(py_lower({alias}.tool_name), ?) > 0")
            params.append(filters["tool_name"].lower())
        if filters.get("thread_id"):
            clauses.append(f"{alias}.thread_id like ? escape '\\'")
            params.append(f"{self._escape_like(filters['thread_id'])}%")
        if filters.get("since"):
            clauses.append(f"coalesce({alias}.created_at, '') >= ?")
            params.append(filters["since"])
        if filters.get("until"):
            clauses.append(f"coalesce({alias}.created_at, '') <= ?")
            params.append(filters["until"])
        return clauses, params

    def _run_fts_search(self, query_text: str, candidate_k: int, filters: dict) -> dict[int, int]:
        queries = build_fts_queries(query_text)
        if not queries:
            return {}
        filter_clauses, filter_params = self._build_sql_filter_clauses(filters, alias="c")
        extra_where = (" and " + " and ".join(filter_clauses)) if filter_clauses else ""
        sql = (
            "select memory_fts.rowid from memory_fts "
            "join chunks c on c.seq = memory_fts.rowid "
            f"where memory_fts match ?{extra_where} "
            "order by bm25(memory_fts) limit ?"
        )
        fts_ranks: dict[int, int] = {}
        rank = 0
        for fts_expr in queries:
            try:
                rows = self._con.execute(sql, [fts_expr, *filter_params, candidate_k]).fetchall()
            except sqlite3.OperationalError:
                continue
            for (rowid,) in rows:
                seq = int(rowid)
                if seq not in fts_ranks:
                    rank += 1
                    fts_ranks[seq] = rank
                    if rank >= candidate_k:
                        return fts_ranks
        return fts_ranks

    def _fetch_chunks_by_seq(self, seqs: list[int]) -> dict[int, dict]:
        if not seqs:
            return {}
        cols = (
            "seq",
            "chunk_id",
            "generation",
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
        out = {}
        for start in range(0, len(seqs), 900):
            chunk_seqs = seqs[start : start + 900]
            placeholders = ",".join("?" for _ in chunk_seqs)
            rows = self._con.execute(
                f"select {', '.join(cols)} from chunks where seq in ({placeholders})",
                chunk_seqs,
            ).fetchall()
            for row in rows:
                item = dict(zip(cols, row))
                item["file_paths"] = json.loads(item["file_paths"]) if item["file_paths"] else []
                out[int(item["seq"])] = item
        return out

    def search(
        self,
        query_text: str,
        query_vector: np.ndarray | None,
        limit: int = 10,
        mode: str = "hybrid",
        filters: dict | None = None,
    ) -> list[dict]:
        filters = filters or {}
        has_filters = any(filters.values())
        explicit_kind = bool(filters.get("kind") or filters.get("messages_only"))
        base_k = max(limit * 12, 160)
        vec_ranks: dict[int, tuple[int, float]] = {}
        fts_ranks: dict[int, int] = {}
        chunk_map: dict[int, dict] = {}

        with self._lock:
            index_size = len(self._index)
            if mode in ("hybrid", "vector") and query_vector is not None and index_size > 0:
                qarr = np.asarray(query_vector, dtype=np.float32)
                probe_sizes = [min(index_size, max(base_k, 400)), min(index_size, 2000), min(index_size, 8000)] if has_filters else [min(index_size, base_k)]
                seen_k = 0
                for probe_k in probe_sizes:
                    if probe_k <= seen_k:
                        break
                    seen_k = probe_k
                    matches = self._index.search(qarr, probe_k)
                    raw_pairs = [(int(k), round(float(1.0 - d), 4)) for k, d in zip(matches.keys, matches.distances)]
                    if not has_filters:
                        for rank, (seq, sim) in enumerate(raw_pairs, start=1):
                            vec_ranks[seq] = (rank, sim)
                        break
                    new_seqs = [seq for seq, _ in raw_pairs if seq not in chunk_map]
                    if new_seqs:
                        chunk_map.update(self._fetch_chunks_by_seq(new_seqs))
                    vec_ranks.clear()
                    matched_rank = 0
                    for seq, sim in raw_pairs:
                        row = chunk_map.get(seq)
                        if row and self._matches_filters(row, filters):
                            matched_rank += 1
                            vec_ranks[seq] = (matched_rank, sim)
                    if matched_rank >= max(limit * 3, 20):
                        break

            if mode in ("hybrid", "fts") and query_text.strip():
                fts_ranks = self._run_fts_search(query_text, max(base_k, 200), filters)

            missing_seqs = [seq for seq in (set(vec_ranks) | set(fts_ranks)) if seq not in chunk_map]
            if missing_seqs:
                chunk_map.update(self._fetch_chunks_by_seq(missing_seqs))

        scored = []
        rrf_k = 60.0
        for seq in set(vec_ranks) | set(fts_ranks):
            chunk = chunk_map.get(seq)
            if not chunk or not self._matches_filters(chunk, filters):
                continue
            v_info = vec_ranks.get(seq)
            f_rank = fts_ranks.get(seq)
            score = 0.0
            if v_info is not None:
                score += 1.0 / (rrf_k + v_info[0])
            if f_rank is not None:
                score += 0.95 / (rrf_k + f_rank)
            score *= chunk_rank_multiplier(chunk, explicit_kind=explicit_kind)
            scored.append(
                {
                    "score": round(score, 6),
                    "vector_score": v_info[1] if v_info else None,
                    "vector_rank": v_info[0] if v_info else None,
                    "fts_rank": f_rank,
                    **chunk,
                }
            )
        scored.sort(key=lambda item: (-item["score"], -(item["vector_score"] or -1.0)))
        return scored[:limit]

    def get_thread(self, thread_id: str, limit: int = 200, messages_only: bool = False) -> list[dict]:
        cols = (
            "seq",
            "chunk_id",
            "kind",
            "thread_id",
            "project_title",
            "run_id",
            "provider",
            "model",
            "tool_name",
            "status",
            "file_paths",
            "created_at",
            "raw_ref",
            "text",
        )
        escaped = thread_id.replace("\\", "\\\\").replace("%", "\\%").replace("_", "\\_")
        params: list = [f"{escaped}%"]
        kind_clause = ""
        if messages_only:
            placeholders = ",".join("?" for _ in MESSAGE_KINDS)
            kind_clause = f" and kind in ({placeholders})"
            params.extend(MESSAGE_KINDS)
        params.append(limit)
        with self._lock:
            rows = self._con.execute(
                f"select {', '.join(cols)} from chunks where thread_id like ? escape '\\'{kind_clause} order by created_at, seq limit ?",
                params,
            ).fetchall()
        out = []
        for row in rows:
            item = dict(zip(cols, row))
            item["file_paths"] = json.loads(item["file_paths"]) if item["file_paths"] else []
            out.append(item)
        return out

    def stats(self) -> dict:
        with self._lock:
            chunks_cnt = self._con.execute("select count(*) from chunks").fetchone()[0]
            tomb_cnt = self._con.execute("select count(*) from tombstones").fetchone()[0]
            files_done = self._con.execute("select count(*) from ingested_files where completed=1").fetchone()[0]
            max_seq = self._con.execute("select max(seq) from chunks").fetchone()[0] or 0
            gen = self.get_meta("active_generation")
            vec_cnt = len(self._index)
            distilled_cnt = 0
            fixes_cnt = 0
            if self._con.execute(
                "select 1 from sqlite_master where type='table' and name='thread_summaries'"
            ).fetchone():
                distilled_cnt = self._con.execute("select count(*) from thread_summaries").fetchone()[0]
            if self._con.execute(
                "select 1 from sqlite_master where type='table' and name='error_fixes'"
            ).fetchone():
                fixes_cnt = self._con.execute("select count(*) from error_fixes").fetchone()[0]
        return {
            "active_generation": gen,
            "chunks": chunks_cnt,
            "vectors": vec_cnt,
            "tombstones": tomb_cnt,
            "ingested_files": files_done,
            "max_seq": max_seq,
            "distilled_threads": distilled_cnt,
            "error_fixes": fixes_cnt,
        }
