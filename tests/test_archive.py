import json
import os
import sqlite3
import tempfile
import unittest
from pathlib import Path

from tabularium import catalog, cloud, doctor, mcp_server, mirror, query, storage, updater
from tabularium.config import DbSource, FileSource
from tabularium.zstd_compat import decompress as zstd_decompress


class ArchivePipelineTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        base = Path(self.tmp.name)
        self.src_files = base / "src_files"
        self.src_files.mkdir()
        self.src_db = base / "statev2.sqlite"
        self.root = base / "archive"
        self._init_source_db()

    def tearDown(self):
        self.tmp.cleanup()

    def _init_source_db(self):
        con = sqlite3.connect(self.src_db)
        con.executescript(
            """
            create table projection_projects(project_id text primary key, title text, workspace_root text, created_at text, updated_at text, deleted_at text);
            create table orchestration_v2_projection_threads(thread_id text primary key, project_id text, title text, default_provider text, provider_instance_id text, runtime_mode text, interaction_mode text, branch text, worktree_path text, payload_json text, created_at text, updated_at text, archived_at text, deleted_at text);
            create table orchestration_v2_projection_runs(run_id text primary key, thread_id text, provider_instance_id text, status text, payload_json text, created_at text, started_at text, finished_at text, updated_at text);
            create table orchestration_v2_projection_messages(message_id text primary key, thread_id text, run_id text, role text, payload_json text, created_at text, updated_at text);
            create table orchestration_v2_projection_turn_items(item_id text primary key, thread_id text, run_id text, type text, status text, payload_json text, started_at text, updated_at text);
            create table orchestration_v2_projection_subagents(subagent_id text primary key, parent_thread_id text, child_thread_id text, status text, payload_json text, created_at text, updated_at text);
            """
        )
        con.execute(
            "insert into projection_projects values('p1','DemoProject','/workspace/demo','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z',null)"
        )
        con.execute(
            "insert into orchestration_v2_projection_threads values('t1','p1','Demo Thread','demo','pi1','auto','default','main',null,'{}','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z',null,null)"
        )
        con.execute(
            "insert into orchestration_v2_projection_messages values('m1','t1','r1','user',?,'2026-01-01T00:00:01Z','2026-01-01T00:00:01Z')",
            (json.dumps({"text": "Token is sk-ant-api03-secretvalue1234567890abcdef and fix bug"}),),
        )
        con.commit()
        con.close()

    def test_ingest_redacts_secrets_in_files_db_and_chunks(self):
        (self.src_files / ".env").write_text("API_KEY=should_never_be_copied_12345\n", encoding="utf-8")
        (self.src_files / "session.jsonl").write_text(
            json.dumps({"msg": "key ghp_1234567890abcdefghij1234567890abcdef"}) + "\n",
            encoding="utf-8",
        )
        file_sources = (FileSource("demo", self.src_files),)
        db_sources = (
            DbSource(
                "t3code",
                self.src_db,
                tables=("projection_*", "orchestration_v2_projection_*"),
            ),
        )
        stats = mirror.run(self.root, file_sources=file_sources, db_sources=db_sources, redact_ingest=True)
        self.assertEqual(stats["demo"]["skipped_secrets"], 1)
        self.assertFalse((self.root / "files/demo/.env").exists())

        kept_jsonl = (self.root / "files/demo/session.jsonl").read_text(encoding="utf-8")
        self.assertNotIn("ghp_1234567890", kept_jsonl)
        self.assertIn("[REDACTED:GITHUB_TOKEN]", kept_jsonl)

        db_rows = query.latest_rows("t3code", "orchestration_v2_projection_messages", self.root)
        self.assertEqual(len(db_rows), 1)
        self.assertNotIn("sk-ant-api03-secretvalue", json.dumps(db_rows))
        self.assertIn("[REDACTED:ANTHROPIC_KEY]", json.dumps(db_rows))

        db_segs = list((self.root / "sync/db/t3code").rglob("*.jsonl.zst"))
        self.assertGreaterEqual(len(db_segs), 1)
        seg_text = zstd_decompress(db_segs[0].read_bytes()).decode("utf-8")
        self.assertNotIn("sk-ant-api03-secretvalue", seg_text)

        chunk_segs = list((self.root / "sync/chunks").rglob("*.jsonl.zst"))
        self.assertGreaterEqual(len(chunk_segs), 1)
        chunk_text = zstd_decompress(chunk_segs[0].read_bytes()).decode("utf-8")
        self.assertNotIn("sk-ant-api03-secretvalue", chunk_text)

    def test_thin_prune_safety_gates_and_incremental_dedup(self):
        db_sources = (
            DbSource(
                "t3code",
                self.src_db,
                tables=("projection_*", "orchestration_v2_projection_*"),
            ),
        )
        mirror.run(self.root, file_sources=(), db_sources=db_sources)

        blocked = cloud.thin_prune_local_data(self.root, vacuum=True, dry_run=False)
        self.assertIn("t3code", blocked["skipped_dbs"])
        self.assertIsNotNone(blocked["catalog"].get("skipped"))

        idx = mirror.open_index(self.root)
        idx.execute("insert or replace into remote_files values('sync/db/t3code/b/p1.jsonl.zst','r:t',10,1.0)")
        idx.execute("insert or replace into remote_files values('sync/chunks/g/c1.jsonl.zst','r:c',10,1.0)")
        idx.execute("update db_sync_coverage set genesis=0 where db='t3code'")
        idx.commit()
        idx.close()
        for p in (self.root / "sync").rglob("*.jsonl.zst"):
            p.unlink()

        no_bf = cloud.thin_prune_local_data(self.root, vacuum=True, dry_run=True)
        self.assertIn("backfill", no_bf["skipped_dbs"].get("t3code", ""))

        idx = mirror.open_index(self.root)
        idx.execute("insert or replace into remote_files values('sync/db/t3code/backfill-1/p1.jsonl.zst','r:bf',10,1.0)")
        idx.execute("update db_sync_coverage set dirty=1, dirty_reason='io error' where db='t3code'")
        idx.commit()
        idx.close()
        dirty = cloud.thin_prune_local_data(self.root, vacuum=True, dry_run=True)
        self.assertIn("dirty", dirty["skipped_dbs"].get("t3code", ""))

        idx = mirror.open_index(self.root)
        idx.execute("update db_sync_coverage set dirty=0, dirty_reason='' where db='t3code'")
        idx.commit()
        idx.close()

        arc = sqlite3.connect(self.root / "db" / "t3code.sqlite")
        arc.execute("update versions set seen_at='2025-12-31T00:00:00Z' where tbl='orchestration_v2_projection_messages'")
        arc.commit()
        arc.close()

        pruned = cloud.thin_prune_local_data(self.root, vacuum=True, dry_run=False)
        self.assertEqual(pruned["skipped_dbs"], {})
        self.assertGreaterEqual(pruned["dbs"]["t3code"]["pruned_rows"], 1)
        self.assertGreaterEqual(pruned["catalog"]["pruned_chunks"], 1)

        with self.assertRaises(RuntimeError):
            catalog.sync_catalog(self.root, rebuild=True)
        with self.assertRaises(RuntimeError):
            list(query.iter_memory_chunks(self.root, since_seq=0))

        con = sqlite3.connect(self.src_db)
        con.execute(
            "insert into orchestration_v2_projection_messages values('m2','t1','r1','assistant',?,'2026-01-02T00:00:01Z','2026-01-02T00:00:01Z')",
            (json.dumps({"text": "Second message after thin prune"}),),
        )
        con.commit()
        con.close()
        os.utime(self.src_db, ns=(t := os.stat(self.src_db).st_mtime_ns + 1, t))
        res = mirror.run(self.root, file_sources=(), db_sources=db_sources)
        self.assertEqual(res["t3code"]["versions"], 1)
        self.assertEqual(res["catalog"]["exported_chunks"], 1)

    def test_token_host_guard_updater_doctor_and_mcp_protocol(self):
        old_env = os.environ.get("TABULARIUM_TOKEN")
        old_cache = cloud._KEYCHAIN_TOKEN_CACHE
        try:
            os.environ["TABULARIUM_TOKEN"] = "tok-env-test"
            self.assertEqual(cloud.resolve_memory_token(), "tok-env-test")
            self.assertTrue(cloud._is_trusted_token_url("http://127.0.0.1:8742/health"))
            self.assertTrue(cloud._is_trusted_token_url("http://100.64.0.10:8742/search"))
            self.assertFalse(cloud._is_trusted_token_url("https://memory.example.com/search"))
            self.assertFalse(cloud._is_trusted_token_url("http://untrusted.example.com/search"))
        finally:
            if old_env is None:
                os.environ.pop("TABULARIUM_TOKEN", None)
            else:
                os.environ["TABULARIUM_TOKEN"] = old_env
            cloud._KEYCHAIN_TOKEN_CACHE = old_cache

        self.assertEqual(updater.parse_version("v1.2.3"), (1, 2, 3))
        self.assertGreater(updater.parse_version("v0.2.0"), updater.parse_version("0.1.0"))

        snippet = doctor.build_mcp_snippet("http://127.0.0.1:8742", client="generic")
        self.assertIn("tabularium", snippet["mcpServers"])

        init_resp = mcp_server.handle_request({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}})
        self.assertEqual(init_resp["result"]["serverInfo"]["name"], "tabularium")
        list_resp = mcp_server.handle_request({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})
        names = {t["name"] for t in list_resp["result"]["tools"]}
        self.assertEqual(
            names,
            {
                "memory_search",
                "memory_thread",
                "memory_status",
                "memory_distilled",
                "memory_error_fix",
                "memory_analytics",
                "memory_audit",
            },
        )

    def test_legacy_madelta1_delta_roundtrip(self):
        from tabularium import storage
        from tabularium.zstd_compat import compress_prefix_delta

        key = b"header-" + b"a" * 2048
        target = key + b"\nappended-tail-data"
        key_name = "0" * 40
        frame = compress_prefix_delta(target, key, level=3)
        legacy_blob = b"MADELTA1" + bytes([len(key_name)]) + key_name.encode() + frame
        parsed_name, _ = storage.delta_header(legacy_blob)
        self.assertEqual(parsed_name, key_name)
        self.assertEqual(storage.apply_delta(legacy_blob, key), target)

    def test_mcp_compact_helpers_and_param_guards(self):
        from tabularium import mcp_server

        self.assertEqual(mcp_server.handle_request([])["error"]["code"], -32600)
        self.assertEqual(mcp_server.handle_request({"jsonrpc": "2.0", "id": 3, "method": "initialize", "params": ["bad"]})["error"]["code"], -32602)
        self.assertEqual(mcp_server.handle_request({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": "bad"})["error"]["code"], -32602)

        compact_projs = mcp_server._compact_projects(
            {
                "projects": [
                    {
                        "project": "Demo",
                        "threads": 42,
                        "active_7d": 5,
                        "last_activity": "2026-12-10T22:00:00Z",
                        "top_models": ["m1", "m2", "m3", "m4"],
                        "top_files": [f"/path/file{i}.py" for i in range(10)],
                        "recent_threads": [
                            {"thread_id": "t" * 30, "updated_at": "2026-12-10T10:00:00Z", "goal": "g" * 300}
                            for _ in range(5)
                        ],
                    }
                ]
            }
        )
        p0 = compact_projs["projects"][0]
        self.assertEqual(len(p0["top_models"]), 3)
        self.assertEqual(len(p0["top_files"]), 5)
        self.assertEqual(len(p0["recent"]), 2)
        self.assertLessEqual(len(p0["recent"][0]["goal"]), 112)

        compact_err = mcp_server._compact_error_fixes(
            {"query": "oom", "results": [{"date": "2026-12-10T01:00:00Z", "project": "Demo", "error": "e" * 1500, "fix": "f" * 1500, "files": [f"f{i}" for i in range(8)]}]},
            max_chars=200,
        )
        self.assertLessEqual(len(compact_err["results"][0]["error"]), 202)
        self.assertEqual(len(compact_err["results"][0]["files"]), 5)

        compact_cards = mcp_server._compact_distilled_cards(
            {
                "query": "zstd",
                "results": [
                    {
                        "score": 0.9,
                        "updated_at": "2026-12-10T20:00:00Z",
                        "project": "Tabularium",
                        "thread_id": "t-1",
                        "goal": "Optimize zstd level",
                        "decisions": "Use zstd level 3 for packs | Keep fsync optional",
                        "outcomes": "Snapshots stay readable || CPU time dropped",
                        "files": ["config.py"],
                    }
                ],
            }
        )
        c0 = compact_cards["results"][0]
        self.assertIsInstance(c0["decisions"], str)
        self.assertIn("zstd level 3", c0["decisions"])
        self.assertIsInstance(c0["outcomes"], str)
        self.assertIn("CPU time dropped", c0["outcomes"])

        compact_an = mcp_server._compact_analytics(
            {"window_days": 7, "since": "2026-12-03T00:00:00Z", "models": [{"model": f"m{i}", "runs": i} for i in range(12)], "by_project": []}
        )
        self.assertTrue(compact_an["truncated"])
        self.assertEqual(compact_an["models"][0]["model"], "m11")
        self.assertEqual(compact_an["total_models"], 12)


if __name__ == "__main__":
    unittest.main()
