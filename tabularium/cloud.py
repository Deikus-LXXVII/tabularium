"""Remote rclone sync/offload, safe local thin-prune, and authenticated memory HTTP client."""

import ipaddress
import json
import os
import shutil
import sqlite3
import subprocess
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
import zlib
from pathlib import Path

from tabularium.config import DEFAULT_MEMORY_URL, DEFAULT_REMOTE, KEYCHAIN_SERVICE, ROOT, SYNC_ZSTD_LEVEL
from tabularium.mirror import open_index
from tabularium.zstd_compat import decompress as zstd_decompress, open_zstd_write


def resolve_rclone() -> str:
    found = shutil.which("rclone")
    if found:
        return found
    for candidate in ("/opt/homebrew/bin/rclone", "/usr/local/bin/rclone", "/usr/bin/rclone"):
        if os.path.isfile(candidate):
            return candidate
    raise FileNotFoundError("rclone binary not found")


def list_remote_sizes(remote_dir: str, timeout: int = 300) -> dict[str, int]:
    rclone_bin = resolve_rclone()
    proc = subprocess.run(
        [rclone_bin, "lsf", "-R", "--files-only", "--fast-list", "--format", "ps", remote_dir],
        capture_output=True,
        text=True,
        timeout=timeout,
    )
    if proc.returncode != 0:
        raise RuntimeError(f"rclone lsf failed ({proc.returncode}): {proc.stderr.strip()[:300]}")
    sizes: dict[str, int] = {}
    for line in proc.stdout.splitlines():
        if ";" not in line:
            continue
        rel, raw_size = line.rsplit(";", 1)
        try:
            sizes[rel] = int(raw_size)
        except ValueError:
            continue
    return sizes


def sync_to_remote(
    root: Path = ROOT,
    remote: str = DEFAULT_REMOTE,
    include_db: bool = False,
    include_packed: bool = False,
    timeout: int = 600,
) -> dict:
    if not remote:
        raise ValueError("remote is required (set TABULARIUM_REMOTE or pass --remote)")
    rclone_bin = resolve_rclone()
    remote_base = remote.rstrip("/")
    results: dict = {"remote": remote_base}

    targets: list[tuple[str, Path, bool]] = [("sync/chunks", root / "sync" / "chunks", True)]
    if include_db:
        targets.append(("sync/db", root / "sync" / "db", True))
    if include_packed:
        targets.append(("packed", root / "packed", False))

    for rel, local_dir, immutable in targets:
        if not local_dir.is_dir() or not any(local_dir.rglob("*")):
            results[rel] = "empty"
            continue
        cmd = [
            rclone_bin,
            "copy",
            str(local_dir),
            f"{remote_base}/{rel}",
            "--transfers",
            "4",
            "--drive-chunk-size",
            "64M",
            "--fast-list",
            "--contimeout",
            "15s",
            "--timeout",
            "60s",
        ]
        if immutable:
            cmd.append("--immutable")
        proc = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout)
        if proc.returncode != 0:
            raise RuntimeError(f"rclone copy {rel} failed ({proc.returncode}): {proc.stderr.strip()[:400]}")
        results[rel] = "ok"
    return results


def offload_to_remote(
    root: Path = ROOT,
    remote: str = DEFAULT_REMOTE,
    include_chunks: bool = True,
    include_db: bool = True,
    include_packed: bool = False,
    dry_run: bool = False,
    timeout: int = 1800,
    skip_upload: bool = False,
) -> dict:
    if not remote:
        raise ValueError("remote is required (set TABULARIUM_REMOTE or pass --remote)")
    remote_base = remote.rstrip("/")
    sync_stats: dict = {}
    if not dry_run and not skip_upload:
        sync_stats = sync_to_remote(
            root,
            remote=remote_base,
            include_db=include_db,
            include_packed=include_packed,
            timeout=timeout,
        )

    targets: list[tuple[str, Path]] = []
    if include_chunks:
        targets.append(("sync/chunks", root / "sync" / "chunks"))
    if include_db:
        targets.append(("sync/db", root / "sync" / "db"))
    if include_packed:
        targets.append(("packed", root / "packed"))

    index = open_index(root)
    now = time.time()
    pruned_files = 0
    pruned_bytes = 0
    unverified_files = 0

    try:
        for subdir, local_base in targets:
            if not local_base.is_dir():
                continue
            remote_sizes = list_remote_sizes(f"{remote_base}/{subdir}", timeout=min(timeout, 600))
            if subdir == "packed":
                for dirpath, _, names in os.walk(local_base):
                    folder = Path(dirpath)
                    if not names:
                        continue
                    folder_files = []
                    all_verified = True
                    for name in names:
                        p = folder / name
                        if not p.is_file():
                            continue
                        rel_sub = p.relative_to(local_base).as_posix()
                        size = p.stat().st_size
                        if remote_sizes.get(rel_sub) == size:
                            folder_files.append((p, f"{subdir}/{rel_sub}", f"{remote_base}/{subdir}/{rel_sub}", size))
                        else:
                            all_verified = False
                            unverified_files += 1
                    is_versions_dir = "versions.d" in folder.parts
                    if is_versions_dir and not all_verified:
                        continue
                    for p, rel_root, remote_path, size in folder_files:
                        if not dry_run:
                            index.execute(
                                "insert or replace into remote_files values(?,?,?,?)",
                                (rel_root, remote_path, size, now),
                            )
                            index.commit()
                            p.unlink()
                        pruned_files += 1
                        pruned_bytes += size
            else:
                for dirpath, _, names in os.walk(local_base):
                    for name in names:
                        p = Path(dirpath, name)
                        if not p.is_file():
                            continue
                        rel_sub = p.relative_to(local_base).as_posix()
                        size = p.stat().st_size
                        if remote_sizes.get(rel_sub) != size:
                            unverified_files += 1
                            continue
                        rel_root = f"{subdir}/{rel_sub}"
                        remote_path = f"{remote_base}/{subdir}/{rel_sub}"
                        if not dry_run:
                            index.execute(
                                "insert or replace into remote_files values(?,?,?,?)",
                                (rel_root, remote_path, size, now),
                            )
                            index.commit()
                            p.unlink()
                        pruned_files += 1
                        pruned_bytes += size
    finally:
        index.close()

    return {
        "remote": remote_base,
        "dry_run": dry_run,
        "synced": sync_stats,
        "pruned_files": pruned_files,
        "pruned_mb": round(pruned_bytes / 1e6, 2),
        "unverified_skipped": unverified_files,
    }


def backfill_db_sync_segments(
    root: Path = ROOT,
    db_name: str | None = None,
    batch_rows: int = 50000,
) -> dict:
    db_dir = root / "db"
    if not db_dir.is_dir():
        return {"exported_dbs": 0, "segments": 0, "rows": 0}
    targets = [db_dir / f"{db_name}.sqlite"] if db_name else sorted(db_dir.glob("*.sqlite"))
    total_segments = 0
    total_rows = 0
    total_bytes = 0
    tmp_dir = root / "tmp-backfill"
    tmp_dir.mkdir(exist_ok=True)
    run_stamp = f"backfill-{time.strftime('%Y%m%dT%H%M%SZ', time.gmtime())}-{time.time_ns() % 1000000:06d}"

    try:
        for db_path in targets:
            if not db_path.exists():
                continue
            name = db_path.stem
            out_dir = root / "sync" / "db" / name / run_stamp
            out_dir.mkdir(parents=True, exist_ok=True)
            con = sqlite3.connect(f"{db_path.resolve().as_uri()}?mode=ro", uri=True, timeout=30)
            part = 0
            count_in_part = 0
            raw_handle = None
            zst_ctx = None
            zst_writer = None
            tmp_path = None
            target_path = None

            def open_part():
                nonlocal part, count_in_part, raw_handle, zst_ctx, zst_writer, tmp_path, target_path
                part += 1
                count_in_part = 0
                target_path = out_dir / f"part-{part:05d}.jsonl.zst"
                tmp_path = tmp_dir / f"{os.getpid()}.backfill.{name}.{part}.zst"
                raw_handle = open(tmp_path, "wb")
                zst_ctx = open_zstd_write(raw_handle, level=SYNC_ZSTD_LEVEL)
                zst_writer = zst_ctx.__enter__()

            def close_part():
                nonlocal raw_handle, zst_ctx, zst_writer, tmp_path, target_path, total_segments, total_bytes
                if zst_ctx is not None:
                    zst_ctx.__exit__(None, None, None)
                    zst_ctx = None
                    zst_writer = None
                if raw_handle is not None:
                    raw_handle.flush()
                    os.fsync(raw_handle.fileno())
                    raw_handle.close()
                    raw_handle = None
                if tmp_path is not None and target_path is not None:
                    os.replace(tmp_path, target_path)
                    total_segments += 1
                    total_bytes += target_path.stat().st_size
                    tmp_path = None
                    target_path = None

            try:
                for tbl, key, sha, seen_at, blob in con.execute(
                    "select tbl, key, sha, seen_at, row from versions order by tbl, key, sha"
                ):
                    if blob is None:
                        continue
                    if zst_writer is None:
                        open_part()
                    row_json = zlib.decompress(blob).decode("utf-8")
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
                    zst_writer.write(line.encode("utf-8"))
                    count_in_part += 1
                    total_rows += 1
                    if count_in_part >= batch_rows:
                        close_part()
                if zst_writer is not None:
                    close_part()
                index_path = root / "index.sqlite"
                if index_path.exists():
                    idx = sqlite3.connect(index_path, timeout=30)
                    try:
                        idx.execute(
                            "create table if not exists db_sync_coverage(db text primary key, genesis int, dirty int, dirty_reason text, updated_at real)"
                        )
                        idx.execute(
                            """insert into db_sync_coverage(db, genesis, dirty, dirty_reason, updated_at)
                               values(?,0,0,'',?)
                               on conflict(db) do update set dirty=0, dirty_reason='', updated_at=excluded.updated_at""",
                            (name, time.time()),
                        )
                        idx.commit()
                    finally:
                        idx.close()
            finally:
                if zst_ctx is not None:
                    zst_ctx.__exit__(None, None, None)
                if raw_handle is not None:
                    raw_handle.close()
                if tmp_path is not None:
                    tmp_path.unlink(missing_ok=True)
                con.close()
    finally:
        for leftover in tmp_dir.iterdir():
            leftover.unlink(missing_ok=True)

    return {
        "batch": run_stamp,
        "segments": total_segments,
        "rows": total_rows,
        "compressed_mb": round(total_bytes / 1e6, 2),
    }


def thin_prune_local_data(
    root: Path = ROOT,
    vacuum: bool = True,
    dry_run: bool = False,
) -> dict:
    """Prune verified local SQLite blobs and catalog texts while preserving lossless incremental dedup."""
    index_path = root / "index.sqlite"
    if not index_path.exists():
        return {"dry_run": dry_run, "error": "index.sqlite not found", "freed_mb": 0.0}

    cat_path = root / "catalog.sqlite"
    last_seen_at = ""
    last_exported_chunk_seq = 0
    if cat_path.exists():
        cat_ro = sqlite3.connect(f"{cat_path.resolve().as_uri()}?mode=ro", uri=True, timeout=30)
        try:
            row = cat_ro.execute("select value from meta where key='last_t3_seen_at'").fetchone()
            last_seen_at = row[0] if row and row[0] else ""
            row = cat_ro.execute("select value from meta where key='last_exported_chunk_seq'").fetchone()
            last_exported_chunk_seq = int(row[0]) if row and row[0] else 0
        finally:
            cat_ro.close()

    index = sqlite3.connect(f"{index_path.resolve().as_uri()}?mode=ro", uri=True, timeout=30)
    db_results: dict[str, dict] = {}
    skipped_dbs: dict[str, str] = {}
    total_before = 0
    total_after = 0

    try:
        has_coverage_tbl = (
            index.execute(
                "select 1 from sqlite_master where type='table' and name='db_sync_coverage'"
            ).fetchone()
            is not None
        )
        db_dir = root / "db"
        if db_dir.is_dir():
            for db_path in sorted(db_dir.glob("*.sqlite")):
                name = db_path.stem
                pending_dir = root / "sync" / "db" / name
                pending = sum(1 for _ in pending_dir.rglob("*.jsonl.zst")) if pending_dir.is_dir() else 0
                if pending > 0:
                    skipped_dbs[name] = f"{pending} pending sync/db segments"
                    continue
                genesis_cov = False
                if has_coverage_tbl:
                    cov = index.execute(
                        "select genesis, dirty, dirty_reason from db_sync_coverage where db=?",
                        (name,),
                    ).fetchone()
                    if cov is not None:
                        if cov[1]:
                            skipped_dbs[name] = f"dirty sync state ({cov[2] or 'segment write failed'}); run backfill-db-sync"
                            continue
                        genesis_cov = bool(cov[0])
                prefix = f"sync/db/{name}/"
                backfill_prefix = f"sync/db/{name}/backfill-"
                remote_count = index.execute(
                    "select count(*) from remote_files where substr(relpath, 1, ?) = ?",
                    (len(prefix), prefix),
                ).fetchone()[0]
                if remote_count == 0:
                    skipped_dbs[name] = "no verified sync/db backup in remote_files"
                    continue
                backfill_count = index.execute(
                    "select count(*) from remote_files where substr(relpath, 1, ?) = ?",
                    (len(backfill_prefix), backfill_prefix),
                ).fetchone()[0]
                if not genesis_cov and backfill_count == 0:
                    skipped_dbs[name] = "no verified backfill-db-sync segment in remote_files"
                    continue
                is_catalog_source = name in ("t3code", "t3")
                if is_catalog_source and not last_seen_at:
                    skipped_dbs[name] = "catalog watermark not set"
                    continue

                size_before = db_path.stat().st_size
                total_before += size_before
                vacuum_skipped = None
                con = sqlite3.connect(db_path, timeout=30)
                try:
                    if is_catalog_source:
                        prunable = con.execute(
                            "select count(*) from versions where row is not null and seen_at < ?",
                            (last_seen_at,),
                        ).fetchone()[0]
                        if not dry_run and prunable > 0:
                            con.execute(
                                "update versions set row = null where row is not null and seen_at < ?",
                                (last_seen_at,),
                            )
                            con.commit()
                            con.execute("pragma wal_checkpoint(truncate)")
                            if vacuum:
                                if shutil.disk_usage(root).free > size_before * 1.15:
                                    con.execute("vacuum")
                                else:
                                    vacuum_skipped = "insufficient free disk space"
                    else:
                        prunable = con.execute(
                            "select count(*) from versions where row is not null"
                        ).fetchone()[0]
                        if not dry_run and prunable > 0:
                            con.execute("update versions set row = null where row is not null")
                            con.commit()
                            con.execute("pragma wal_checkpoint(truncate)")
                            if vacuum:
                                if shutil.disk_usage(root).free > size_before * 1.15:
                                    con.execute("vacuum")
                                else:
                                    vacuum_skipped = "insufficient free disk space"
                finally:
                    con.close()
                size_after = db_path.stat().st_size
                total_after += size_after
                entry = {
                    "pruned_rows": prunable,
                    "before_mb": round(size_before / 1e6, 2),
                    "after_mb": round(size_after / 1e6, 2),
                }
                if vacuum_skipped:
                    entry["vacuum_skipped"] = vacuum_skipped
                db_results[name] = entry

        catalog_result: dict = {"skipped": None}
        if cat_path.exists():
            pending_chunks_dir = root / "sync" / "chunks"
            pending_chunks = (
                sum(1 for _ in pending_chunks_dir.rglob("*.jsonl.zst")) if pending_chunks_dir.is_dir() else 0
            )
            chunk_prefix = "sync/chunks/"
            remote_chunks = index.execute(
                "select count(*) from remote_files where substr(relpath, 1, ?) = ?",
                (len(chunk_prefix), chunk_prefix),
            ).fetchone()[0]
            if pending_chunks > 0:
                catalog_result["skipped"] = f"{pending_chunks} pending sync/chunks segments"
            elif remote_chunks == 0:
                catalog_result["skipped"] = "no verified sync/chunks backup in remote_files"
            elif last_exported_chunk_seq <= 0:
                catalog_result["skipped"] = "last_exported_chunk_seq is 0"
            else:
                cat_before = cat_path.stat().st_size
                total_before += cat_before
                cat_vacuum_skipped = None
                cat = sqlite3.connect(cat_path, timeout=30)
                try:
                    prunable_chunks = cat.execute(
                        "select count(*) from memory_chunks where seq <= ? and text != ''",
                        (last_exported_chunk_seq,),
                    ).fetchone()[0]
                    msg_count = cat.execute("select count(*) from messages").fetchone()[0]
                    act_count = cat.execute("select count(*) from actions").fetchone()[0]
                    if not dry_run and (prunable_chunks > 0 or msg_count > 0 or act_count > 0):
                        cat.execute(
                            "update memory_chunks set text = '' where seq <= ? and text != ''",
                            (last_exported_chunk_seq,),
                        )
                        cat.execute("delete from search_fts where rowid <= ?", (last_exported_chunk_seq,))
                        cat.execute("delete from messages")
                        cat.execute("delete from actions")
                        cat.execute(
                            "insert or replace into meta values('thin_pruned_at', ?)",
                            (time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),),
                        )
                        cat.execute(
                            "insert or replace into meta values('thin_pruned_max_seq', ?)",
                            (str(last_exported_chunk_seq),),
                        )
                        cat.commit()
                        cat.execute("pragma wal_checkpoint(truncate)")
                        if vacuum:
                            if shutil.disk_usage(root).free > cat_before * 1.15:
                                cat.execute("vacuum")
                            else:
                                cat_vacuum_skipped = "insufficient free disk space"
                finally:
                    cat.close()
                cat_after = cat_path.stat().st_size
                total_after += cat_after
                catalog_result = {
                    "pruned_chunks": prunable_chunks,
                    "cleared_messages": msg_count,
                    "cleared_actions": act_count,
                    "before_mb": round(cat_before / 1e6, 2),
                    "after_mb": round(cat_after / 1e6, 2),
                }
                if cat_vacuum_skipped:
                    catalog_result["vacuum_skipped"] = cat_vacuum_skipped
    finally:
        index.close()

    return {
        "dry_run": dry_run,
        "vacuum": vacuum,
        "dbs": db_results,
        "skipped_dbs": skipped_dbs,
        "catalog": catalog_result,
        "freed_mb": round(max(0, total_before - total_after) / 1e6, 2),
    }


def stream_remote_file(remote_path: str, decompress_zst: bool = False) -> bytes:
    rclone_bin = resolve_rclone()
    proc = subprocess.run([rclone_bin, "cat", remote_path], capture_output=True, timeout=300)
    if proc.returncode != 0:
        raise RuntimeError(f"rclone cat failed ({proc.returncode}): {proc.stderr.decode(errors='replace')[:300]}")
    return zstd_decompress(proc.stdout) if decompress_zst else proc.stdout


_KEYCHAIN_TOKEN_CACHE: tuple[float, str] | None = None
_KEYCHAIN_TOKEN_TTL_SEC = 300.0


def _is_trusted_token_url(url: str) -> bool:
    parsed = urllib.parse.urlparse(url)
    host = (parsed.hostname or "").lower()
    if not host:
        return False
    if parsed.scheme not in ("http", "https"):
        return False
    if host in ("127.0.0.1", "localhost", "::1"):
        return True
    try:
        addr = ipaddress.ip_address(host)
        if addr in ipaddress.ip_network("100.64.0.0/10"):
            return True
    except ValueError:
        pass
    extra_hosts = {
        h.strip().lower()
        for h in os.environ.get("TABULARIUM_TRUSTED_HOSTS", "").split(",")
        if h.strip()
    }
    return parsed.scheme == "https" and host in extra_hosts


class _SafeRedirectHandler(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        redirected = super().redirect_request(req, fp, code, msg, headers, newurl)
        if redirected is None:
            return None
        old_origin = urllib.parse.urlparse(req.full_url)
        new_origin = urllib.parse.urlparse(redirected.full_url)
        if (old_origin.scheme, old_origin.hostname, old_origin.port) != (
            new_origin.scheme,
            new_origin.hostname,
            new_origin.port,
        ):
            redirected.remove_header("Authorization")
            redirected.remove_unredirected_header("Authorization")
        return redirected


_HTTP_OPENER = urllib.request.build_opener(_SafeRedirectHandler)


def resolve_memory_token(force_refresh: bool = False) -> str:
    global _KEYCHAIN_TOKEN_CACHE
    env_token = os.environ.get("TABULARIUM_TOKEN", "").strip()
    if env_token:
        return env_token
    now = time.monotonic()
    if not force_refresh and _KEYCHAIN_TOKEN_CACHE is not None:
        cached_at, cached_val = _KEYCHAIN_TOKEN_CACHE
        if cached_val and (now - cached_at) <= _KEYCHAIN_TOKEN_TTL_SEC:
            return cached_val
    if sys.platform == "darwin":
        try:
            proc = subprocess.run(
                ["security", "find-generic-password", "-s", KEYCHAIN_SERVICE, "-w"],
                capture_output=True,
                text=True,
                timeout=5,
            )
            if proc.returncode == 0:
                val = proc.stdout.strip()
                if val:
                    _KEYCHAIN_TOKEN_CACHE = (now, val)
                    return val
        except (OSError, subprocess.SubprocessError):
            pass
    return ""


def _http_json(url: str, payload: dict | None = None, timeout: int = 30) -> dict:
    data = json.dumps(payload, ensure_ascii=False).encode("utf-8") if payload is not None else None
    headers = {"Accept": "application/json"}
    if _is_trusted_token_url(url):
        token = resolve_memory_token()
        if token:
            headers["Authorization"] = f"Bearer {token}"
    if data is not None:
        headers["Content-Type"] = "application/json; charset=utf-8"
    req = urllib.request.Request(url, data=data, headers=headers, method="POST" if data is not None else "GET")
    try:
        with _HTTP_OPENER.open(req, timeout=timeout) as resp:
            return json.loads(resp.read().decode("utf-8"))
    except urllib.error.HTTPError as exc:
        body = exc.read().decode("utf-8", errors="replace")
        raise RuntimeError(f"HTTP {exc.code}: {body[:400]}") from exc
    except urllib.error.URLError as exc:
        raise RuntimeError(f"connection failed to {url}: {exc.reason}") from exc


def memory_health(base_url: str = DEFAULT_MEMORY_URL, timeout: int = 10) -> dict:
    return _http_json(f"{base_url.rstrip('/')}/health", timeout=timeout)


def memory_trigger_sync(base_url: str = DEFAULT_MEMORY_URL, timeout: int = 10) -> dict:
    return _http_json(f"{base_url.rstrip('/')}/sync", payload={}, timeout=timeout)


def memory_search(
    query_text: str,
    base_url: str = DEFAULT_MEMORY_URL,
    limit: int = 10,
    mode: str = "hybrid",
    filters: dict | None = None,
    timeout: int = 30,
) -> dict:
    payload = {"query": query_text, "limit": limit, "mode": mode, **(filters or {})}
    return _http_json(f"{base_url.rstrip('/')}/search", payload=payload, timeout=timeout)


def memory_thread(
    thread_id: str,
    base_url: str = DEFAULT_MEMORY_URL,
    limit: int = 200,
    messages_only: bool = False,
    timeout: int = 20,
) -> dict:
    encoded = urllib.parse.quote(thread_id, safe="")
    flag = "&messages_only=1" if messages_only else ""
    return _http_json(f"{base_url.rstrip('/')}/thread/{encoded}?limit={limit}{flag}", timeout=timeout)


def memory_distilled(
    query_text: str = "",
    base_url: str = DEFAULT_MEMORY_URL,
    limit: int = 8,
    project: str = "",
    since: str = "",
    timeout: int = 20,
) -> dict:
    payload = {"query": query_text, "limit": limit, "project": project, "since": since}
    return _http_json(f"{base_url.rstrip('/')}/distilled/search", payload=payload, timeout=timeout)


def memory_projects(base_url: str = DEFAULT_MEMORY_URL, timeout: int = 20) -> dict:
    return _http_json(f"{base_url.rstrip('/')}/distilled/projects", timeout=timeout)


def memory_error_fix(
    query_text: str,
    base_url: str = DEFAULT_MEMORY_URL,
    limit: int = 6,
    project: str = "",
    timeout: int = 20,
) -> dict:
    payload = {"query": query_text, "limit": limit, "project": project}
    return _http_json(f"{base_url.rstrip('/')}/errors/search", payload=payload, timeout=timeout)


def memory_analytics(base_url: str = DEFAULT_MEMORY_URL, days: int = 30, timeout: int = 30) -> dict:
    return _http_json(f"{base_url.rstrip('/')}/analytics/models?days={int(days)}", timeout=timeout)


def memory_audit(base_url: str = DEFAULT_MEMORY_URL, days: int = 7, timeout: int = 30) -> dict:
    return _http_json(f"{base_url.rstrip('/')}/audit?days={int(days)}", timeout=timeout)


def memory_refresh_intelligence(base_url: str = DEFAULT_MEMORY_URL, timeout: int = 120) -> dict:
    return _http_json(f"{base_url.rstrip('/')}/intelligence/refresh", payload={}, timeout=timeout)
