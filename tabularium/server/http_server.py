"""HTTP API server with dual-bind support, per-key TTL cache, and Bearer token auth."""

import hmac
import json
import os
import signal
import socket
import sys
import threading
import time
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, unquote, urlparse

from tabularium.config import ROOT
from tabularium.server import intelligence
from tabularium.server.config import Settings
from tabularium.server.embedder import FastEmbedder
from tabularium.server.store import MemoryStore
from tabularium.server.worker import SyncWorker

LOOPBACK_HOSTS = frozenset({"127.0.0.1", "localhost", "::1"})


class _IPv6ThreadingHTTPServer(ThreadingHTTPServer):
    address_family = socket.AF_INET6


def _load_server_token(data_dir: Path) -> str:
    env_tok = os.environ.get("TABULARIUM_TOKEN", "").strip()
    if env_tok:
        return env_tok
    for candidate in (data_dir / "server.env", data_dir.parent / "server.env", ROOT / "server.env"):
        if candidate.is_file():
            try:
                for line in candidate.read_text(encoding="utf-8").splitlines():
                    stripped = line.strip()
                    if stripped.startswith("TABULARIUM_TOKEN="):
                        val = stripped.split("=", 1)[1].strip().strip("'\"")
                        if val:
                            return val
            except OSError:
                continue
    return ""


class TTLCache:
    def __init__(self, ttl_sec: float = 300.0):
        self.ttl_sec = ttl_sec
        self._lock = threading.Lock()
        self._key_locks: dict[tuple, threading.Lock] = {}
        self._entries: dict[tuple, tuple[float, dict]] = {}

    def get_or_compute(self, key: tuple, compute):
        now = time.monotonic()
        with self._lock:
            hit = self._entries.get(key)
            if hit is not None and now - hit[0] <= self.ttl_sec:
                return hit[1]
            key_lock = self._key_locks.setdefault(key, threading.Lock())
        with key_lock:
            now = time.monotonic()
            with self._lock:
                hit = self._entries.get(key)
                if hit is not None and now - hit[0] <= self.ttl_sec:
                    return hit[1]
            value = compute()
            with self._lock:
                self._entries[key] = (time.monotonic(), value)
                if len(self._entries) > 64:
                    oldest = min(self._entries.items(), key=lambda item: item[1][0])[0]
                    del self._entries[oldest]
                    self._key_locks.pop(oldest, None)
            return value

    def clear(self) -> None:
        with self._lock:
            self._entries.clear()


def make_handler(
    settings: Settings,
    store: MemoryStore,
    embedder: FastEmbedder,
    worker: SyncWorker,
    started_at: float,
    auth_token: str = "",
    cache: TTLCache | None = None,
):
    cache = cache if cache is not None else TTLCache(ttl_sec=300.0)

    def current_watermark() -> str:
        return store.get_meta("intelligence_max_seq") or "0"

    class MemoryHandler(BaseHTTPRequestHandler):
        timeout = 30

        def log_message(self, fmt, *args):
            sys.stdout.write(f"{time.strftime('%Y-%m-%d %H:%M:%S')} {self.address_string()} {fmt % args}\n")
            sys.stdout.flush()

        def _send_json(self, code: int, payload: dict) -> None:
            body = json.dumps(payload, ensure_ascii=False).encode("utf-8")
            self.send_response(code)
            self.send_header("Content-Type", "application/json; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def _check_host(self) -> bool:
            host_hdr = (self.headers.get("Host") or "").strip().lower()
            if not host_hdr:
                return True
            host_only = host_hdr
            if host_only.startswith("["):
                host_only = host_only[1:].split("]", 1)[0]
            elif ":" in host_only:
                host_only = host_only.rsplit(":", 1)[0]
            allowed = set(LOOPBACK_HOSTS) | {h.strip().lower() for h in settings.bind_host.split(",") if h.strip()}
            if "0.0.0.0" in allowed or "::" in allowed or host_only in allowed:
                return True
            if self.headers.get("Origin"):
                self._send_json(HTTPStatus.FORBIDDEN, {"error": "forbidden host"})
                return False
            if not auth_token:
                self._send_json(HTTPStatus.FORBIDDEN, {"error": "forbidden host"})
                return False
            return True

        def _check_auth(self) -> bool:
            if not self._check_host():
                return False
            if not auth_token:
                return True
            header = (self.headers.get("Authorization") or "").encode("utf-8", errors="ignore")
            expected = f"Bearer {auth_token}".encode("utf-8")
            if hmac.compare_digest(header, expected):
                return True
            self._send_json(HTTPStatus.UNAUTHORIZED, {"error": "unauthorized"})
            return False

        def _read_json(self) -> dict:
            length = int(self.headers.get("Content-Length", "0"))
            if length <= 0:
                return {}
            if length > 1 << 20:
                raise ValueError("request body too large")
            raw = self.rfile.read(length)
            data = json.loads(raw.decode("utf-8"))
            if not isinstance(data, dict):
                raise ValueError("JSON body must be an object")
            return data

        def do_GET(self):
            try:
                parsed = urlparse(self.path)
                if parsed.path == "/health":
                    wstat = worker.status()
                    if auth_token:
                        wstat = {
                            "state": wstat.get("state"),
                            "last_sync_at": wstat.get("last_sync_at"),
                            "pending_files": wstat.get("pending_files"),
                        }
                    self._send_json(
                        HTTPStatus.OK,
                        {
                            "status": "ok",
                            "model": settings.model_name,
                            "vector_dim": settings.vector_dim,
                            "uptime_sec": round(time.time() - started_at, 1),
                            "store": store.stats(),
                            "worker": wstat,
                        },
                    )
                    return
                if not self._check_auth():
                    return
                if parsed.path.startswith("/thread/"):
                    thread_id = unquote(parsed.path.removeprefix("/thread/")).strip()
                    if not thread_id:
                        self._send_json(HTTPStatus.BAD_REQUEST, {"error": "thread_id required"})
                        return
                    qs = parse_qs(parsed.query)
                    try:
                        limit = max(1, min(int(qs.get("limit", ["200"])[0]), 1000))
                    except ValueError:
                        self._send_json(HTTPStatus.BAD_REQUEST, {"error": "limit must be an integer"})
                        return
                    messages_only = qs.get("messages_only", ["0"])[0].lower() in ("1", "true", "yes")
                    items = store.get_thread(thread_id, limit=limit, messages_only=messages_only)
                    self._send_json(HTTPStatus.OK, {"thread_id": thread_id, "count": len(items), "chunks": items})
                    return
                if parsed.path == "/distilled/projects":
                    wm = current_watermark()
                    payload = cache.get_or_compute(
                        ("projects", wm),
                        lambda: {
                            "count": 0,
                            "projects": intelligence.get_project_passports(store._con, store._lock),
                        },
                    )
                    payload = {**payload, "count": len(payload["projects"])}
                    self._send_json(HTTPStatus.OK, payload)
                    return
                if parsed.path == "/analytics/models":
                    qs = parse_qs(parsed.query)
                    try:
                        days = max(1, min(int(qs.get("days", ["30"])[0]), 365))
                    except ValueError:
                        self._send_json(HTTPStatus.BAD_REQUEST, {"error": "days must be an integer"})
                        return
                    wm = current_watermark()
                    payload = cache.get_or_compute(
                        ("analytics", days, wm),
                        lambda: intelligence.compute_model_analytics(store._con, store._lock, days=days),
                    )
                    self._send_json(HTTPStatus.OK, payload)
                    return
                if parsed.path == "/audit":
                    qs = parse_qs(parsed.query)
                    try:
                        days = max(1, min(int(qs.get("days", ["7"])[0]), 90))
                    except ValueError:
                        self._send_json(HTTPStatus.BAD_REQUEST, {"error": "days must be an integer"})
                        return
                    wm = current_watermark()
                    payload = cache.get_or_compute(
                        ("audit", days, wm),
                        lambda: intelligence.compute_weekly_audit(store._con, store._lock, days=days),
                    )
                    self._send_json(HTTPStatus.OK, payload)
                    return
                self._send_json(HTTPStatus.NOT_FOUND, {"error": "not found"})
            except Exception as exc:
                self._send_json(HTTPStatus.INTERNAL_SERVER_ERROR, {"error": f"{type(exc).__name__}: {exc}"})

        def do_POST(self):
            try:
                if not self._check_auth():
                    return
                parsed = urlparse(self.path)
                if parsed.path == "/sync":
                    worker.trigger_sync()
                    self._send_json(HTTPStatus.ACCEPTED, {"status": "sync_triggered", "worker": worker.status()})
                    return
                if parsed.path == "/intelligence/refresh":
                    res = intelligence.refresh_intelligence(store._con, store._lock)
                    cache.clear()
                    self._send_json(HTTPStatus.OK, {"status": "ok", **res})
                    return
                if parsed.path == "/distilled/search":
                    try:
                        body = self._read_json()
                    except Exception as exc:
                        self._send_json(HTTPStatus.BAD_REQUEST, {"error": str(exc)})
                        return
                    query_text = str(body.get("query") or "").strip()
                    try:
                        limit = max(1, min(int(body.get("limit", 8)), 200))
                    except (TypeError, ValueError):
                        self._send_json(HTTPStatus.BAD_REQUEST, {"error": "limit must be an integer"})
                        return
                    project = str(body.get("project") or "").strip()
                    since = str(body.get("since") or "").strip()
                    t0 = time.perf_counter()
                    results = intelligence.search_distilled(
                        store._con, store._lock, query_text, limit=limit, project=project, since=since
                    )
                    self._send_json(
                        HTTPStatus.OK,
                        {
                            "query": query_text,
                            "count": len(results),
                            "elapsed_ms": round((time.perf_counter() - t0) * 1000, 1),
                            "results": results,
                        },
                    )
                    return
                if parsed.path == "/errors/search":
                    try:
                        body = self._read_json()
                    except Exception as exc:
                        self._send_json(HTTPStatus.BAD_REQUEST, {"error": str(exc)})
                        return
                    query_text = str(body.get("query") or "").strip()
                    try:
                        limit = max(1, min(int(body.get("limit", 6)), 50))
                    except (TypeError, ValueError):
                        self._send_json(HTTPStatus.BAD_REQUEST, {"error": "limit must be an integer"})
                        return
                    project = str(body.get("project") or "").strip()
                    t0 = time.perf_counter()
                    results = intelligence.search_error_fixes(
                        store._con, store._lock, query_text, limit=limit, project=project
                    )
                    self._send_json(
                        HTTPStatus.OK,
                        {
                            "query": query_text,
                            "count": len(results),
                            "elapsed_ms": round((time.perf_counter() - t0) * 1000, 1),
                            "results": results,
                        },
                    )
                    return
                if parsed.path == "/search":
                    try:
                        body = self._read_json()
                    except Exception as exc:
                        self._send_json(HTTPStatus.BAD_REQUEST, {"error": str(exc)})
                        return
                    raw_query = body.get("query")
                    if not isinstance(raw_query, str) or not raw_query.strip():
                        self._send_json(HTTPStatus.BAD_REQUEST, {"error": "query must be a non-empty string"})
                        return
                    query_text = raw_query.strip()
                    mode = body.get("mode", "hybrid")
                    if mode not in ("hybrid", "vector", "fts"):
                        self._send_json(HTTPStatus.BAD_REQUEST, {"error": "invalid mode"})
                        return
                    try:
                        limit = max(1, min(int(body.get("limit", 10)), 100))
                    except (TypeError, ValueError):
                        self._send_json(HTTPStatus.BAD_REQUEST, {"error": "limit must be an integer"})
                        return
                    filters: dict = {
                        k: str(body.get(k))
                        for k in ("project", "model", "provider", "kind", "tool_name", "thread_id", "since", "until")
                        if body.get(k) is not None and str(body.get(k))
                    }
                    raw_messages_only = body.get("messages_only")
                    if raw_messages_only is True or (
                        isinstance(raw_messages_only, str) and raw_messages_only.lower() in ("1", "true", "yes")
                    ):
                        filters["messages_only"] = True
                    t0 = time.perf_counter()
                    qvec = embedder.embed_query(query_text) if mode in ("hybrid", "vector") else None
                    results = store.search(query_text, qvec, limit=limit, mode=mode, filters=filters)
                    self._send_json(
                        HTTPStatus.OK,
                        {
                            "query": query_text,
                            "mode": mode,
                            "count": len(results),
                            "elapsed_ms": round((time.perf_counter() - t0) * 1000, 1),
                            "results": results,
                        },
                    )
                    return
                self._send_json(HTTPStatus.NOT_FOUND, {"error": "not found"})
            except Exception as exc:
                self._send_json(HTTPStatus.INTERNAL_SERVER_ERROR, {"error": f"{type(exc).__name__}: {exc}"})

    return MemoryHandler


def run_server(settings: Settings | None = None) -> None:
    cfg = settings or Settings()
    started_at = time.time()
    auth_token = _load_server_token(cfg.data_dir)
    hosts = [h.strip() for h in cfg.bind_host.split(",") if h.strip()] or ["127.0.0.1"]
    allow_unauth_remote = os.environ.get("TABULARIUM_ALLOW_UNAUTH_REMOTE", "").strip().lower() in ("1", "true", "yes")
    if not auth_token and any(h not in LOOPBACK_HOSTS for h in hosts) and not allow_unauth_remote:
        raise SystemExit(
            "Refusing to bind non-loopback address without TABULARIUM_TOKEN. "
            "Set TABULARIUM_TOKEN or pass TABULARIUM_ALLOW_UNAUTH_REMOTE=1."
        )

    store = MemoryStore(cfg.db_path, cfg.index_path, cfg.vector_dim)
    intelligence.ensure_intelligence_schema(store._con)
    embedder = FastEmbedder(
        cfg.model_name,
        cfg.model_cache_dir,
        cfg.ort_threads,
        cfg.max_text_chars,
        cfg.vector_dim,
        onnx_repo=cfg.onnx_repo,
        onnx_file=cfg.onnx_file,
        max_tokens=cfg.max_tokens,
        infer_batch_size=cfg.infer_batch_size,
    )
    worker = SyncWorker(cfg, store, embedder)
    cache = TTLCache(ttl_sec=300.0)
    handler = make_handler(cfg, store, embedder, worker, started_at, auth_token=auth_token, cache=cache)
    servers: list[ThreadingHTTPServer] = []
    try:
        for host in hosts:
            cls = _IPv6ThreadingHTTPServer if ":" in host else ThreadingHTTPServer
            servers.append(cls((host, cfg.bind_port), handler))
    except Exception:
        for srv in servers:
            srv.server_close()
        store.close()
        raise

    started_servers: list[ThreadingHTTPServer] = []
    started_lock = threading.Lock()
    stop_requested = threading.Event()

    def warm_cache() -> None:
        try:
            wm = store.get_meta("intelligence_max_seq") or "0"
            cache.get_or_compute(
                ("projects", wm),
                lambda: {
                    "count": 0,
                    "projects": intelligence.get_project_passports(store._con, store._lock),
                },
            )
            cache.get_or_compute(
                ("analytics", 30, wm),
                lambda: intelligence.compute_model_analytics(store._con, store._lock, days=30),
            )
            cache.get_or_compute(
                ("audit", 7, wm),
                lambda: intelligence.compute_weekly_audit(store._con, store._lock, days=7),
            )
        except Exception as exc:
            print(f"cache pre-warm error: {exc}", flush=True)

    def shutdown_handler(signum, frame):
        stop_requested.set()
        with started_lock:
            targets = list(started_servers)
        for srv in targets:
            threading.Thread(target=srv.shutdown, daemon=True).start()

    signal.signal(signal.SIGTERM, shutdown_handler)
    signal.signal(signal.SIGINT, shutdown_handler)

    worker.start()
    threading.Thread(target=warm_cache, daemon=True, name="tabularium-warm-cache").start()
    bound = ", ".join(f"http://[{h}]:{cfg.bind_port}" if ":" in h else f"http://{h}:{cfg.bind_port}" for h in hosts)
    mode = f"rclone={cfg.rclone_remote}" if cfg.rclone_remote else f"local={cfg.chunks_dir}"
    print(f"tabularium-server listening on {bound} ({mode}) model={cfg.model_name}", flush=True)

    def serve_server(srv: ThreadingHTTPServer) -> None:
        with started_lock:
            if stop_requested.is_set():
                return
            started_servers.append(srv)
        srv.serve_forever()

    extra_threads = [threading.Thread(target=serve_server, args=(srv,), daemon=True) for srv in servers[1:]]
    for th in extra_threads:
        th.start()
    try:
        serve_server(servers[0])
    finally:
        with started_lock:
            targets = [s for s in started_servers if s is not servers[0]]
        for srv in targets:
            srv.shutdown()
        for th in extra_threads:
            th.join(timeout=5)
        worker.stop()
        store.close()
        for srv in servers:
            srv.server_close()


if __name__ == "__main__":
    run_server()
