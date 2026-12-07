import json
import tempfile
import threading
import unittest
import urllib.error
import urllib.request
from http.server import ThreadingHTTPServer
from pathlib import Path

try:
    import numpy as np
    import usearch

    HAS_SERVER_DEPS = True
except ImportError:
    HAS_SERVER_DEPS = False


class DummyEmbedder:
    def __init__(self, dim: int = 16):
        self.dim = dim

    def _vec(self, text: str):
        arr = np.zeros(self.dim, dtype=np.float32)
        for idx, ch in enumerate(text.encode("utf-8")):
            arr[idx % self.dim] += (ch % 31) + 1.0
        norm = float(np.linalg.norm(arr))
        return arr / norm if norm > 0 else arr

    def embed_passages(self, records: list[dict]):
        return np.vstack([self._vec(r.get("text") or "") for r in records])

    def embed_query(self, query_text: str):
        return self._vec(query_text)


@unittest.skipUnless(HAS_SERVER_DEPS, "server optional deps (numpy, usearch) not installed")
class ServerTests(unittest.TestCase):
    def setUp(self):
        from tabularium.server.config import Settings
        from tabularium.server.store import MemoryStore

        self.tmp = tempfile.TemporaryDirectory()
        data_dir = Path(self.tmp.name) / "server"
        chunks_dir = Path(self.tmp.name) / "sync" / "chunks"
        chunks_dir.mkdir(parents=True)
        self.settings = Settings(
            data_dir=data_dir,
            chunks_dir_override=chunks_dir,
            vector_dim=16,
            rclone_remote="",
        )
        self.store = MemoryStore(self.settings.db_path, self.settings.index_path, vector_dim=16)
        self.embedder = DummyEmbedder(dim=16)

    def tearDown(self):
        self.store.close()
        self.tmp.cleanup()

    def test_local_worker_ingest_redacts_secrets_and_serves_authenticated_api(self):
        from tabularium.server import intelligence
        from tabularium.server.http_server import make_handler
        from tabularium.server.worker import SyncWorker
        from tabularium.zstd_compat import compress as zstd_compress

        seg_dir = self.settings.chunks_dir / "gen-20260101T000000Z-000001" / "2026-01-01"
        seg_dir.mkdir(parents=True)
        records = [
            {
                "seq": 1,
                "chunk_id": "msg:1",
                "content_sha256": "h1",
                "kind": "user_message",
                "thread_id": "thr-1",
                "project_title": "DemoApp",
                "run_id": "run-1",
                "provider": "demo",
                "model": "demo-model",
                "text": "Fix HTTP 429 error with key sk-ant-api03-1234567890abcdef1234567890",
                "created_at": "2026-01-01T10:00:00Z",
            },
            {
                "seq": 2,
                "chunk_id": "act:2",
                "content_sha256": "h2",
                "kind": "command_execution",
                "thread_id": "thr-1",
                "project_title": "DemoApp",
                "run_id": "run-1",
                "provider": "demo",
                "model": "demo-model",
                "tool_name": "command_execution",
                "status": "failed",
                "text": "[command_execution] (failed)\nInput: curl https://api.example.com\nOutput: HTTP 429 Too Many Requests",
                "created_at": "2026-01-01T10:01:00Z",
            },
            {
                "seq": 3,
                "chunk_id": "msg:3",
                "content_sha256": "h3",
                "kind": "assistant_message",
                "thread_id": "thr-1",
                "project_title": "DemoApp",
                "run_id": "run-1",
                "provider": "demo",
                "model": "demo-model",
                "text": "Fixed the HTTP 429 rate limit by adding exponential backoff and request batching in client.py.",
                "created_at": "2026-01-01T10:02:00Z",
            },
        ]
        payload = "\n".join(json.dumps(r) for r in records).encode("utf-8")
        (seg_dir / "chunks-00001.jsonl.zst").write_bytes(zstd_compress(payload))

        worker = SyncWorker(self.settings, self.store, self.embedder)
        res = worker.ingest_once(pull=True)
        self.assertEqual(res["embedded"], 3)

        stored = self.store.get_thread("thr-1", messages_only=True)
        self.assertEqual(len(stored), 2)
        self.assertNotIn("sk-ant-api03", stored[0]["text"])
        self.assertIn("[REDACTED:ANTHROPIC_KEY]", stored[0]["text"])

        fixes = intelligence.search_error_fixes(self.store._con, self.store._lock, "HTTP 429")
        self.assertEqual(len(fixes), 1)
        self.assertIn("backoff", fixes[0]["fix"])

        handler = make_handler(self.settings, self.store, self.embedder, worker, 0.0, auth_token="secret-tok")
        httpd = ThreadingHTTPServer(("127.0.0.1", 0), handler)
        port = httpd.server_address[1]
        th = threading.Thread(target=httpd.serve_forever, daemon=True)
        th.start()
        try:
            base = f"http://127.0.0.1:{port}"
            with urllib.request.urlopen(f"{base}/health", timeout=5) as r:
                self.assertEqual(r.status, 200)
            with self.assertRaises(urllib.error.HTTPError) as ctx:
                urllib.request.urlopen(f"{base}/distilled/projects", timeout=5)
            self.assertEqual(ctx.exception.code, 401)
            req = urllib.request.Request(
                f"{base}/distilled/projects",
                headers={"Authorization": "Bearer secret-tok"},
            )
            with urllib.request.urlopen(req, timeout=5) as r:
                data = json.loads(r.read().decode("utf-8"))
                self.assertEqual(data["count"], 1)
                self.assertEqual(data["projects"][0]["project"], "DemoApp")
        finally:
            httpd.shutdown()
            httpd.server_close()


if __name__ == "__main__":
    unittest.main()
