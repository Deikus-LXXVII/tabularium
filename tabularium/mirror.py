"""Immutable, secret-scrubbed file and SQLite session archiver."""

import fcntl
import fnmatch
import hashlib
import json
import os
import sqlite3
import sys
import time
import zlib
from datetime import datetime, timezone
from pathlib import Path

from tabularium import storage
from tabularium.config import (
    DB_SOURCES,
    FILE_SOURCES,
    FSYNC_FILES,
    FULL_SCAN_EVERY,
    MARK_COLUMNS,
    PACK_EVERY,
    REDACT_INGEST,
    ROOT,
    SYNC_ZSTD_LEVEL,
    UNREADABLE,
)
from tabularium.redact import is_binary_sample, is_secret_filename, redact_json_row, redact_text_bytes
from tabularium.zstd_compat import open_zstd_write

STREAM_REDACT_CHUNK_BYTES = 4 << 20
STREAM_REDACT_OVERLAP_BYTES = 4096


def open_index(root: Path) -> sqlite3.Connection:
    con = sqlite3.connect(root / "index.sqlite", timeout=30)
    con.executescript(
        """
        create table if not exists files(store text, relpath text, size int, mtime_ns int, kept int,
                                         primary key(store, relpath));
        create table if not exists db_state(name text primary key, stamp text, full_at real);
        create table if not exists marks(db text, tbl text, mark, primary key(db, tbl));
        create table if not exists runs(started real, seconds real, stats text);
        create table if not exists db_stats(name text primary key, row_count int, version_count int, updated_at real);
        create table if not exists remote_files(relpath text primary key, remote_path text, size int, uploaded_at real);
        create table if not exists db_sync_coverage(db text primary key, genesis int, dirty int, dirty_reason text, updated_at real);
        """
    )
    con.commit()
    return con


def ensure_archive_db_schema(arc: sqlite3.Connection) -> None:
    arc.execute(
        """create table if not exists versions(tbl text, key text, sha text, seen_at text, row blob,
                                               primary key(tbl, key, sha)) without rowid"""
    )
    arc.execute("create index if not exists versions_key_idx on versions(tbl, key, sha)")
    arc.execute("create index if not exists versions_seen_idx on versions(seen_at)")


def _stream_redact_to_file(src, dst_tmp: Path) -> int:
    total_written = 0
    carry = b""
    with open(dst_tmp, "wb") as out:
        while True:
            chunk = src.read(STREAM_REDACT_CHUNK_BYTES)
            if not chunk:
                break
            window = carry + chunk
            if len(window) > STREAM_REDACT_OVERLAP_BYTES:
                scrubbed = redact_text_bytes(window)
                cut = max(0, len(scrubbed) - STREAM_REDACT_OVERLAP_BYTES)
                nl = scrubbed.rfind(b"\n", max(0, cut - 1024), cut + 1)
                if nl != -1:
                    cut = nl + 1
                out.write(scrubbed[:cut])
                total_written += cut
                carry = scrubbed[cut:]
            else:
                carry = window
        if carry:
            tail = redact_text_bytes(carry)
            out.write(tail)
            total_written += len(tail)
        out.flush()
        if FSYNC_FILES:
            os.fsync(out.fileno())
    return total_written


def archive_file(
    src_path: Path,
    dst: Path,
    known,
    root: Path,
    store: str,
    rel: str,
    redact_ingest: bool = REDACT_INGEST,
):
    with open(src_path, "rb") as src:
        st = os.fstat(src.fileno())
        head = src.read(8192)
        src.seek(0)
        scrub_text = redact_ingest and not is_binary_sample(head)
        if scrub_text:
            tmp = root / "tmp" / f"{os.getpid()}.part"
            written = _stream_redact_to_file(src, tmp)
            if not storage.same_stat(os.fstat(src.fileno()), st):
                tmp.unlink(missing_ok=True)
                return "busy", st, 0
            replaced = dst.exists()
            if replaced:
                if dst.stat().st_size == written and storage.sha_file(dst) == storage.sha_file(tmp):
                    tmp.unlink()
                    return "unchanged", st, written
                storage.keep_version(root, store, rel, dst)
            os.replace(tmp, dst)
            return ("replaced" if replaced else "new"), st, written

        if dst.exists():
            old_size = dst.stat().st_size
            if st.st_size >= old_size and dst.stat().st_nlink == 1 and storage.starts_with(src, dst, old_size):
                storage.fsync_write(dst, "ab", storage.chunks_of(src))
                if not storage.same_stat(os.fstat(src.fileno()), st) or dst.stat().st_size != st.st_size:
                    os.truncate(dst, old_size)
                    return "busy", st, old_size
                return "grown", st, st.st_size
            src.seek(0)
        tmp = root / "tmp" / f"{os.getpid()}.part"
        storage.fsync_write(tmp, "wb", storage.chunks_of(src))
        if not storage.same_stat(os.fstat(src.fileno()), st) or tmp.stat().st_size != st.st_size:
            tmp.unlink()
            return "busy", st, 0
        replaced = dst.exists()
        if replaced:
            storage.keep_version(root, store, rel, dst)
        os.replace(tmp, dst)
        return ("replaced" if replaced else "new"), st, st.st_size


def archive_files(
    source,
    root: Path,
    index: sqlite3.Connection,
    redact_ingest: bool = REDACT_INGEST,
) -> dict:
    stats = {"new": 0, "grown": 0, "replaced": 0, "busy": 0, "skipped_secrets": 0, "errors": 0}
    if not source.root.is_dir():
        return stats
    (root / "tmp").mkdir(exist_ok=True)
    for leftover in (root / "tmp").iterdir():
        leftover.unlink()
    known = {
        relpath: (size, mtime_ns, kept)
        for relpath, size, mtime_ns, kept in index.execute(
            "select relpath, size, mtime_ns, kept from files where store=?",
            (source.name,),
        )
    }
    remote_packed = {
        relpath: remote_path
        for relpath, remote_path in index.execute(
            "select relpath, remote_path from remote_files where substr(relpath, 1, 15) = 'packed/files.d/'"
        )
    }
    for dirpath, dirs, names in os.walk(source.root):
        dirs[:] = [d for d in dirs if not any(fnmatch.fnmatch(d, pat) for pat in source.prune)]
        for name in names:
            src = Path(dirpath, name)
            rel = src.relative_to(source.root).as_posix()
            if redact_ingest and is_secret_filename(name):
                stats["skipped_secrets"] += 1
                continue
            if any(fnmatch.fnmatch(name, pat) for pat in source.skip):
                continue
            if source.only and not any(fnmatch.fnmatch(name, pat) for pat in source.only):
                continue
            try:
                st = src.lstat()
                if not os.path.isfile(src) or src.is_symlink():
                    continue
                dst = root / "files" / source.name / rel
                was = known.get(rel)
                packed_rel = storage.packed_path(root, dst).relative_to(root).as_posix()
                is_remote_packed = packed_rel in remote_packed
                if was and was[:2] == (st.st_size, st.st_mtime_ns) and (
                    storage.kept_somewhere(root, dst) or is_remote_packed
                ):
                    continue
                storage.make_room(root, source.name, rel)
                if not dst.exists() and storage.packed_path(root, dst).exists():
                    storage.unpack(root, dst)
                elif not dst.exists() and is_remote_packed:
                    from tabularium.cloud import stream_remote_file

                    restored = stream_remote_file(remote_packed[packed_rel], decompress_zst=True)
                    dst.parent.mkdir(parents=True, exist_ok=True)
                    storage.fsync_write(dst, "wb", [restored])
                    index.execute("delete from remote_files where relpath=?", (packed_rel,))
                    index.commit()
                    remote_packed.pop(packed_rel, None)
                dst.parent.mkdir(parents=True, exist_ok=True)
                kind, st, kept = archive_file(src, dst, was, root, source.name, rel, redact_ingest=redact_ingest)
                if kind in stats:
                    stats[kind] += 1
                if kind != "busy":
                    index.execute(
                        "insert or replace into files values(?,?,?,?,?)",
                        (source.name, rel, st.st_size, st.st_mtime_ns, kept),
                    )
                    index.commit()
            except (*UNREADABLE, RuntimeError) as exc:
                stats["errors"] += 1
                print(f"{source.name}/{rel}: {type(exc).__name__}: {exc}", file=sys.stderr)
    return stats


def wanted(source, table: str) -> bool:
    hit = lambda pats: any(fnmatch.fnmatch(table, pat) for pat in pats)
    return hit(source.tables) and not hit(source.skip)


def is_event_driven_table(source, table: str) -> bool:
    if not source.event_driven_tables:
        return True
    return any(fnmatch.fnmatch(table, pat) for pat in source.event_driven_tables)


def mark_column(con: sqlite3.Connection, table: str, source) -> str | None:
    names = [col[1] for col in con.execute(f'pragma table_info("{table}")')]
    return dict(source.marks).get(table) or next((col for col in MARK_COLUMNS if col in names), None)


def has_leading_index(con: sqlite3.Connection, table: str, column: str) -> bool:
    cols = con.execute(f'pragma table_info("{table}")').fetchall()
    if column not in [col[1] for col in cols]:
        return False
    pk_cols = [col[1] for col in sorted(cols, key=lambda c: c[5]) if col[5]]
    if pk_cols and pk_cols[0] == column:
        return True
    for row in con.execute(f'pragma index_list("{table}")'):
        idx_name = row[1]
        idx_cols = [info[2] for info in con.execute(f'pragma index_info("{idx_name}")')]
        if idx_cols and idx_cols[0] == column:
            return True
    return False


def row_query(con: sqlite3.Connection, table: str, omitted: tuple[str, ...] = ()) -> str:
    cols = con.execute(f'pragma table_info("{table}")').fetchall()
    omitted_set = set(omitted)
    quote = lambda col: '"' + col.replace('"', '""') + '"'
    pk = [col[1] for col in sorted(cols, key=lambda c: c[5]) if col[5]]
    key = "json_array(" + ", ".join(quote(col) for col in pk) + ")" if pk else "rowid"
    kept_cols = [col for col in cols if col[1] not in omitted_set]
    fields = ", ".join(
        f"'{col[1]}', case typeof({quote(col[1])}) when 'blob' then hex({quote(col[1])}) else {quote(col[1])} end"
        for col in kept_cols
    )
    return f"select cast({key} as text), json_object({fields}) from {quote(table)}"


def db_stamp(path: Path) -> str:
    parts = []
    for candidate in (path, Path(str(path) + "-wal")):
        if candidate.exists():
            st = candidate.stat()
            parts.append(f"{st.st_size}:{st.st_mtime_ns}")
    return "|".join(parts)


def detect_touched_threads(
    src: sqlite3.Connection,
    source,
    tables: list[str],
    index: sqlite3.Connection,
    full_due: bool,
) -> tuple[set[str] | None, int | None]:
    if full_due or not source.event_table or source.event_table not in tables:
        return None, None
    event_col = mark_column(src, source.event_table, source)
    if not event_col:
        return None, None
    row = index.execute(
        "select mark from marks where db=? and tbl=?",
        (source.name, source.event_table),
    ).fetchone()
    if not row or row[0] is None:
        return None, None
    event_mark = row[0]
    still_present = src.execute(
        f'select 1 from "{source.event_table}" where "{event_col}" = ?',
        (event_mark,),
    ).fetchone()
    if not still_present:
        return None, None
    snapshot_max = src.execute(f'select max("{event_col}") from "{source.event_table}"').fetchone()[0]
    if snapshot_max is None:
        return None, None
    touched = {
        r[0]
        for r in src.execute(
            f'select distinct stream_id from "{source.event_table}" '
            f'where "{event_col}" > ? and "{event_col}" <= ? and aggregate_kind = ?',
            (event_mark, snapshot_max, "thread"),
        )
        if r[0] is not None
    }
    if source.active_threads_query:
        try:
            for (thread_id,) in src.execute(source.active_threads_query):
                if thread_id is not None:
                    touched.add(thread_id)
        except sqlite3.Error:
            pass
    return touched, snapshot_max


def iter_table_rows(
    src: sqlite3.Connection,
    table: str,
    base_query: str,
    col: str | None,
    mark,
    upper_bound,
    full: bool,
    touched_threads: set[str] | None,
    use_thread_filter: bool,
):
    if use_thread_filter:
        if not touched_threads:
            return
        thread_list = sorted(touched_threads)
        for i in range(0, len(thread_list), 200):
            batch = thread_list[i : i + 200]
            placeholders = ",".join("?" * len(batch))
            yield from src.execute(f'{base_query} where "thread_id" in ({placeholders})', batch)
        return
    if not full and col and mark is not None:
        if upper_bound is not None:
            yield from src.execute(
                f'{base_query} where "{col}" >= ? and "{col}" <= ?',
                (mark, upper_bound),
            )
        else:
            yield from src.execute(f'{base_query} where "{col}" >= ?', (mark,))
        return
    if upper_bound is not None and col:
        yield from src.execute(f'{base_query} where "{col}" <= ?', (upper_bound,))
        return
    yield from src.execute(base_query)


def write_db_sync_segment(root: Path, db_name: str, records: list[tuple[str, str, str, str, str]]) -> str | None:
    if not records:
        return None
    day = time.strftime("%Y-%m-%d", time.gmtime())
    out_dir = root / "sync" / "db" / db_name / day
    out_dir.mkdir(parents=True, exist_ok=True)
    stamp = f"{time.strftime('%Y%m%dT%H%M%SZ', time.gmtime())}-{os.getpid()}-{time.time_ns() % 1000000:06d}"
    tmp_dir = root / "tmp"
    tmp_dir.mkdir(exist_ok=True)
    tmp_path = tmp_dir / f"{stamp}.{db_name}.dbseg.zst"
    target_path = out_dir / f"{stamp}.jsonl.zst"
    try:
        with open(tmp_path, "wb") as raw:
            with open_zstd_write(raw, level=SYNC_ZSTD_LEVEL) as out:
                for tbl, key, sha, seen_at, row_json in records:
                    line = (
                        '{"tbl":'
                        + json.dumps(tbl)
                        + ',"key":'
                        + json.dumps(key)
                        + ',"sha":'
                        + json.dumps(sha)
                        + ',"seen_at":'
                        + json.dumps(seen_at)
                        + ',"row":'
                        + row_json
                        + "}\n"
                    )
                    out.write(line.encode("utf-8"))
            raw.flush()
            os.fsync(raw.fileno())
        os.replace(tmp_path, target_path)
    finally:
        tmp_path.unlink(missing_ok=True)
    return target_path.relative_to(root).as_posix()


def update_db_stats_cache(
    index: sqlite3.Connection,
    arc: sqlite3.Connection,
    db_name: str,
    prior: tuple[int, int] | None,
    added_versions: int,
    added_new_keys: int,
) -> None:
    if prior is None:
        versions, keys = arc.execute("select count(*), count(distinct tbl || key) from versions").fetchone()
    else:
        keys = prior[0] + added_new_keys
        versions = prior[1] + added_versions
    index.execute(
        "insert or replace into db_stats values(?,?,?,?)",
        (db_name, keys, versions, time.time()),
    )


def archive_db(
    source,
    root: Path,
    index: sqlite3.Connection,
    full_every: float = FULL_SCAN_EVERY,
    emit_sync: bool = True,
    redact_ingest: bool = REDACT_INGEST,
) -> dict:
    started = time.time()
    stats: dict = {"versions": 0, "skipped_tables": []}
    if not source.path.exists():
        return stats
    stamp = db_stamp(source.path)
    was_stamp, full_at = index.execute(
        "select stamp, full_at from db_state where name=?",
        (source.name,),
    ).fetchone() or (None, 0)
    full_due = started - full_at >= full_every
    if stamp == was_stamp and not full_due:
        stats["unchanged"] = True
        return stats
    (root / "db").mkdir(exist_ok=True)
    arc = sqlite3.connect(root / "db" / f"{source.name}.sqlite", timeout=30)
    ensure_archive_db_schema(arc)
    was_empty_db = arc.execute("select 1 from versions limit 1").fetchone() is None
    if was_empty_db and emit_sync:
        index.execute(
            "insert or ignore into db_sync_coverage(db, genesis, dirty, dirty_reason, updated_at) values(?,1,0,'',?)",
            (source.name, started),
        )
        index.commit()
    src = sqlite3.connect(f"{source.path.resolve().as_uri()}?mode=ro", uri=True, timeout=30)
    now = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.%fZ")
    omit_map = dict(source.omit_columns)
    committed_sync_records: list[tuple[str, str, str, str, str]] = []
    added_new_keys = 0
    prior_stats = index.execute(
        "select row_count, version_count from db_stats where name=?",
        (source.name,),
    ).fetchone()
    index.execute("delete from db_stats where name=?", (source.name,))
    index.commit()
    try:
        tables = [
            row[0]
            for row in src.execute(
                "select name from sqlite_master where type='table' "
                "and name not like 'sqlite_%' and sql not like 'CREATE VIRTUAL%'"
            )
        ]
        touched_threads, snapshot_max = detect_touched_threads(src, source, tables, index, full_due)
        if touched_threads is not None:
            stats["mode"] = "event"
            stats["touched_threads"] = len(touched_threads)
        deferred_event_mark: tuple[str, object] | None = None
        for table in tables:
            if not wanted(source, table):
                stats["skipped_tables"].append(table)
                continue
            col = mark_column(src, table, source)
            mark_row = index.execute(
                "select mark from marks where db=? and tbl=?",
                (source.name, table),
            ).fetchone()
            seeded = mark_row is not None
            mark = mark_row[0] if mark_row else None
            is_event_tbl = table == source.event_table
            use_thread_filter = (
                touched_threads is not None
                and seeded
                and not is_event_tbl
                and is_event_driven_table(source, table)
                and has_leading_index(src, table, "thread_id")
                and not (col is not None and has_leading_index(src, table, col))
            )
            full = (not use_thread_filter) and (col is None or mark is None or full_due)
            upper_bound = snapshot_max if (is_event_tbl and snapshot_max is not None) else None
            new_mark = None
            if is_event_tbl and snapshot_max is not None:
                new_mark = snapshot_max
            elif col and not use_thread_filter:
                new_mark = src.execute(f'select max("{col}") from "{table}"').fetchone()[0]
            elif col and use_thread_filter and touched_threads:
                new_mark = mark
            base_query = row_query(src, table, omit_map.get(table, ()))
            known_pairs: set[tuple[str, str]] | None = None
            known_keys: set[str] | None = None
            if full:
                known_pairs = set(arc.execute("select key, sha from versions where tbl=?", (table,)))
                known_keys = {k for k, _ in known_pairs}
            table_sync_records: list[tuple[str, str, str, str, str]] = []
            for key, raw_row_json in iter_table_rows(
                src, table, base_query, col, mark, upper_bound, full, touched_threads, use_thread_filter
            ):
                row_json = redact_json_row(raw_row_json) if redact_ingest else raw_row_json
                sha = hashlib.sha1(row_json.encode()).hexdigest()
                if known_pairs is not None:
                    if (key, sha) in known_pairs:
                        continue
                    known_pairs.add((key, sha))
                    if known_keys is not None and key not in known_keys:
                        known_keys.add(key)
                        added_new_keys += 1
                else:
                    if arc.execute(
                        "select 1 from versions where tbl=? and key=? and sha=?",
                        (table, key, sha),
                    ).fetchone():
                        continue
                    if not arc.execute(
                        "select 1 from versions where tbl=? and key=? limit 1",
                        (table, key),
                    ).fetchone():
                        added_new_keys += 1
                arc.execute(
                    "insert into versions values(?,?,?,?,?)",
                    (table, key, sha, now, zlib.compress(row_json.encode(), 6)),
                )
                stats["versions"] += 1
                if emit_sync:
                    table_sync_records.append((table, key, sha, now, row_json))
            if emit_sync and table_sync_records:
                index.execute(
                    """insert into db_sync_coverage(db, genesis, dirty, dirty_reason, updated_at)
                       values(?,0,1,'sync segment pending write',?)
                       on conflict(db) do update set dirty=1, dirty_reason='sync segment pending write', updated_at=excluded.updated_at""",
                    (source.name, time.time()),
                )
                index.commit()
            arc.commit()
            if table_sync_records:
                committed_sync_records.extend(table_sync_records)
            stored_mark = new_mark if new_mark is not None else mark
            if is_event_tbl:
                deferred_event_mark = (table, stored_mark)
            else:
                index.execute("insert or replace into marks values(?,?,?)", (source.name, table, stored_mark))
        if deferred_event_mark is not None:
            index.execute(
                "insert or replace into marks values(?,?,?)",
                (source.name, deferred_event_mark[0], deferred_event_mark[1]),
            )
        update_db_stats_cache(index, arc, source.name, prior_stats, stats["versions"], added_new_keys)
    finally:
        try:
            if emit_sync and committed_sync_records:
                segment = write_db_sync_segment(root, source.name, committed_sync_records)
                if segment:
                    stats["sync_segment"] = segment
                    index.execute(
                        """update db_sync_coverage set dirty=0, dirty_reason='', updated_at=?
                           where db=? and dirty_reason='sync segment pending write'""",
                        (time.time(), source.name),
                    )
                    index.commit()
        except OSError as exc:
            err_msg = f"{type(exc).__name__}: {exc}"
            stats["sync_error"] = err_msg
            index.execute(
                """insert into db_sync_coverage(db, genesis, dirty, dirty_reason, updated_at)
                   values(?,0,1,?,?)
                   on conflict(db) do update set dirty=1, dirty_reason=excluded.dirty_reason, updated_at=excluded.updated_at""",
                (source.name, err_msg, time.time()),
            )
            index.commit()
            print(f"sync segment {source.name}: {err_msg}", file=sys.stderr)
        finally:
            src.close()
            arc.close()
    index.execute(
        "insert or replace into db_state values(?,?,?)",
        (source.name, stamp, started if full_due else full_at),
    )
    index.commit()
    return stats


def read_row(blob: bytes):
    return json.loads(zlib.decompress(blob))


def run(
    root: Path = ROOT,
    file_sources=FILE_SOURCES,
    db_sources=DB_SOURCES,
    update_catalog: bool = True,
    redact_ingest: bool = REDACT_INGEST,
) -> dict:
    if not storage.on_its_volume(root):
        sys.exit(f"{root} is on an unmounted volume. Nothing archived.")
    root.mkdir(parents=True, mode=0o700, exist_ok=True)
    with open(root / ".lock", "w") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            sys.exit("another run is in progress")
        started = time.time()
        index = open_index(root)
        stats: dict = {}
        for source in file_sources:
            stats[source.name] = archive_files(source, root, index, redact_ingest=redact_ingest)
        marker = root / "packed-at"
        if not marker.exists() or time.time() - marker.stat().st_mtime > PACK_EVERY:
            stats["pack"] = storage.pack(root)
            marker.touch()
        for source in db_sources:
            try:
                stats[source.name] = archive_db(source, root, index, redact_ingest=redact_ingest)
            except sqlite3.Error as exc:
                stats[source.name] = {"error": str(exc)}
        primary_db = root / "db" / "t3code.sqlite"
        if not primary_db.exists():
            primary_db = root / "db" / "t3.sqlite"
        if update_catalog and primary_db.exists():
            db_key = primary_db.stem
            db_stats = stats.get(db_key, {})
            changed = isinstance(db_stats, dict) and db_stats.get("versions", 0) > 0
            if changed or not (root / "catalog.sqlite").exists():
                try:
                    from tabularium.catalog import sync_catalog

                    stats["catalog"] = sync_catalog(root)
                except Exception as exc:
                    stats["catalog"] = {"error": f"{type(exc).__name__}: {exc}"}
        remote = os.environ.get("TABULARIUM_REMOTE", "").strip()
        thin_mode = os.environ.get("TABULARIUM_THIN_MODE", "").strip().lower() in ("1", "true", "yes")
        cat_stats = stats.get("catalog", {})
        chunks_changed = isinstance(cat_stats, dict) and (
            cat_stats.get("exported_chunks", 0) > 0 or cat_stats.get("exported_deletes", 0) > 0
        )
        db_changed = any(
            isinstance(stats.get(src.name), dict) and stats[src.name].get("sync_segment")
            for src in db_sources
        )
        if remote and (chunks_changed or (thin_mode and db_changed)):
            try:
                from tabularium.cloud import offload_to_remote, sync_to_remote, thin_prune_local_data

                if thin_mode:
                    stats["remote_offload"] = offload_to_remote(
                        root,
                        remote=remote,
                        include_chunks=True,
                        include_db=True,
                        include_packed=False,
                        dry_run=False,
                    )
                    stats["thin_prune"] = thin_prune_local_data(
                        root,
                        vacuum="pack" in stats,
                        dry_run=False,
                    )
                else:
                    stats["remote_sync"] = sync_to_remote(root, remote=remote, include_db=False)
            except Exception as exc:
                err_key = "thin_mode_error" if thin_mode else "remote_sync"
                stats[err_key] = {"warning": f"{type(exc).__name__}: {exc}"}
        seconds = round(time.time() - started, 1)
        index.execute("insert into runs values(?,?,?)", (started, seconds, json.dumps(stats)))
        index.commit()
        index.close()
        return {"seconds": seconds, **stats}
