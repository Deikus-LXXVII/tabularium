"""Background sync worker supporting local chunk directories and remote rclone sources."""

import io
import json
import subprocess
import threading
import time
from pathlib import Path

from tabularium.redact import redact_secrets
from tabularium.server import intelligence
from tabularium.server.config import Settings
from tabularium.server.embedder import FastEmbedder
from tabularium.server.store import MemoryStore
from tabularium.zstd_compat import open_zstd_read


def read_zst_lines(path: Path):
    with open_zstd_read(path) as reader:
        text_stream = io.TextIOWrapper(reader, encoding="utf-8")
        for line in text_stream:
            stripped = line.strip()
            if stripped:
                yield stripped


def segment_sort_key(relpath: str) -> tuple:
    parts = relpath.split("/")
    day = parts[-2] if len(parts) >= 2 else ""
    name = parts[-1]
    return (day, 1 if name.startswith("tombstones-") else 0, name)


class SyncWorker:
    def __init__(self, settings: Settings, store: MemoryStore, embedder: FastEmbedder):
        self.settings = settings
        self.store = store
        self.embedder = embedder
        self._stop = threading.Event()
        self._wakeup = threading.Event()
        self._thread: threading.Thread | None = None
        self._status_lock = threading.Lock()
        self._status = {
            "state": "starting",
            "last_sync_at": None,
            "last_error": None,
            "last_intelligence_error": None,
            "pending_files": 0,
            "current_file": None,
            "chunks_embedded_total": 0,
            "chunks_per_sec": 0.0,
        }

    def status(self) -> dict:
        with self._status_lock:
            return dict(self._status)

    def _set_status(self, **updates) -> None:
        with self._status_lock:
            self._status.update(updates)

    def start(self) -> None:
        self._cleanup_tmp()
        self._thread = threading.Thread(target=self._loop, name="tabularium-worker", daemon=True)
        self._thread.start()

    def trigger_sync(self) -> None:
        self._wakeup.set()

    def stop(self) -> None:
        self._stop.set()
        self._wakeup.set()
        if self._thread is not None:
            self._thread.join(timeout=15)

    def _cleanup_tmp(self) -> None:
        tmp_dir = self.settings.data_dir / "tmp"
        if tmp_dir.is_dir():
            for leftover in tmp_dir.iterdir():
                leftover.unlink(missing_ok=True)

    def _rclone_base(self) -> list[str]:
        cmd = [self.settings.rclone_bin]
        if self.settings.rclone_config:
            cmd.extend(["--config", self.settings.rclone_config])
        return cmd

    def list_remote_files(self) -> list[str]:
        cmd = self._rclone_base() + [
            "lsf",
            "-R",
            "--files-only",
            "--fast-list",
            "--drive-pacer-min-sleep",
            "100ms",
            self.settings.rclone_remote,
        ]
        res = subprocess.run(cmd, capture_output=True, text=True, timeout=180)
        if res.returncode != 0:
            if "directory not found" in res.stderr.lower():
                return []
            raise RuntimeError(f"rclone lsf failed ({res.returncode}): {res.stderr.strip()[:400]}")
        return [line.strip() for line in res.stdout.splitlines() if line.strip().endswith(".jsonl.zst")]

    def download_remote_file(self, relpath: str) -> Path:
        tmp_dir = self.settings.data_dir / "tmp"
        tmp_dir.mkdir(parents=True, exist_ok=True)
        local_path = tmp_dir / Path(relpath).name
        remote_file = f"{self.settings.rclone_remote.rstrip('/')}/{relpath}"
        cmd = self._rclone_base() + [
            "copyto",
            "--drive-pacer-min-sleep",
            "100ms",
            remote_file,
            str(local_path),
        ]
        try:
            res = subprocess.run(cmd, capture_output=True, text=True, timeout=300)
        except Exception:
            local_path.unlink(missing_ok=True)
            raise
        if res.returncode != 0:
            local_path.unlink(missing_ok=True)
            raise RuntimeError(f"rclone copyto failed ({res.returncode}): {res.stderr.strip()[:400]}")
        return local_path

    def discover_local_files(self) -> tuple[str | None, list[tuple[str, Path]]]:
        root = self.settings.chunks_dir
        if not root.is_dir():
            return None, []
        gens = sorted(p.name for p in root.iterdir() if p.is_dir() and p.name.startswith("gen-"))
        if not gens:
            return None, []
        latest_gen = gens[-1]
        gen_dir = root / latest_gen
        files = []
        for path in gen_dir.rglob("*.jsonl.zst"):
            rel = path.relative_to(root).as_posix()
            files.append((rel, path))
        files.sort(key=lambda item: segment_sort_key(item[0]))
        return latest_gen, files

    def discover_remote_generation(self) -> tuple[str | None, list[str]]:
        relpaths = self.list_remote_files()
        gens = sorted({p.split("/", 1)[0] for p in relpaths if p.startswith("gen-") and "/" in p})
        if not gens:
            return None, []
        latest_gen = gens[-1]
        prefix = f"{latest_gen}/"
        gen_files = [p for p in relpaths if p.startswith(prefix)]
        gen_files.sort(key=segment_sort_key)
        return latest_gen, gen_files

    def reconcile_missing_vectors(self) -> int:
        repaired = 0
        while not self._stop.is_set():
            missing = self.store.missing_vector_records(limit=self.settings.embed_batch_size)
            if not missing:
                break
            vectors = self.embedder.embed_passages(missing)
            repaired += self.store.add_vectors_only([int(r["seq"]) for r in missing], vectors)
        if repaired:
            self.store.save_vectors()
        return repaired

    def _flush_batches(
        self,
        batch_upserts: list[dict],
        batch_deletes: list[dict],
        rel: str,
        generation: str,
        line_num: int,
        completed: bool,
        save_now: bool,
        started: float,
        total_embedded_before: int,
    ) -> tuple[int, int]:
        added = 0
        removed = 0
        if batch_upserts:
            vectors = self.embedder.embed_passages(batch_upserts)
            added = self.store.upsert_batch(batch_upserts, vectors)
            batch_upserts.clear()
            elapsed = max(0.001, time.perf_counter() - started)
            with self._status_lock:
                self._status["chunks_embedded_total"] += added
                self._status["chunks_per_sec"] = round((total_embedded_before + added) / elapsed, 2)
        if batch_deletes:
            removed = self.store.apply_tombstones(batch_deletes)
            batch_deletes.clear()
        if save_now or completed:
            self.store.save_vectors()
            self.store.set_file_progress(rel, generation, line_num, completed=completed)
        return added, removed

    def ingest_once(self, pull: bool = True) -> dict:
        self._set_status(state="reconciling", last_error=None)
        self.reconcile_missing_vectors()
        self._set_status(state="listing", last_error=None)
        use_remote = pull and bool(self.settings.rclone_remote)
        if use_remote:
            generation, rel_files = self.discover_remote_generation()
            work_items: list[tuple[str, Path | None]] = [(rel, None) for rel in rel_files]
        else:
            generation, local_files = self.discover_local_files()
            work_items = [(rel, path) for rel, path in local_files]

        if not generation or not work_items:
            self._set_status(
                state="idle",
                pending_files=0,
                current_file=None,
                last_sync_at=time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            )
            return {"generation": generation, "embedded": 0, "tombstones": 0}

        if not self.store.ensure_generation(generation):
            self._set_status(state="idle", pending_files=0, current_file=None)
            return {"generation": generation, "skipped": "older generation"}

        pending: list[tuple[str, Path | None, int]] = []
        for rel, local_path in work_items:
            done_lines, completed = self.store.get_file_progress(rel)
            if not completed:
                pending.append((rel, local_path, done_lines))

        self._set_status(state="indexing" if pending else "idle", pending_files=len(pending))
        total_embedded = 0
        total_tombstones = 0
        started = time.perf_counter()

        for idx, (rel, local_path, done_lines) in enumerate(pending):
            if self._stop.is_set():
                break
            self._set_status(current_file=rel, pending_files=len(pending) - idx)
            downloaded_temp = False
            path = local_path
            try:
                if path is None:
                    self._set_status(state="downloading", current_file=rel)
                    path = self.download_remote_file(rel)
                    downloaded_temp = True
                self._set_status(state="indexing", current_file=rel)
                batch_upserts: list[dict] = []
                batch_deletes: list[dict] = []
                since_checkpoint = 0
                line_num = 0
                for line_num, raw_line in enumerate(read_zst_lines(path), start=1):
                    if line_num <= done_lines:
                        continue
                    if self._stop.is_set():
                        self._flush_batches(
                            batch_upserts,
                            batch_deletes,
                            rel,
                            generation,
                            line_num - 1,
                            completed=False,
                            save_now=True,
                            started=started,
                            total_embedded_before=total_embedded,
                        )
                        break
                    try:
                        rec = json.loads(raw_line)
                    except json.JSONDecodeError:
                        continue
                    if not isinstance(rec, dict):
                        continue
                    if rec.get("op") == "delete":
                        batch_deletes.append(rec)
                    else:
                        rec["generation"] = rec.get("generation") or generation
                        if rec.get("text"):
                            rec["text"] = redact_secrets(rec["text"])
                        batch_upserts.append(rec)
                    since_checkpoint += 1
                    if len(batch_upserts) >= self.settings.embed_batch_size:
                        save_now = since_checkpoint >= self.settings.checkpoint_every
                        added, removed = self._flush_batches(
                            batch_upserts,
                            batch_deletes,
                            rel,
                            generation,
                            line_num,
                            completed=False,
                            save_now=save_now,
                            started=started,
                            total_embedded_before=total_embedded,
                        )
                        total_embedded += added
                        total_tombstones += removed
                        if save_now:
                            since_checkpoint = 0
                    elif len(batch_deletes) >= 200:
                        added, removed = self._flush_batches(
                            batch_upserts,
                            batch_deletes,
                            rel,
                            generation,
                            line_num,
                            completed=False,
                            save_now=True,
                            started=started,
                            total_embedded_before=total_embedded,
                        )
                        total_embedded += added
                        total_tombstones += removed
                        since_checkpoint = 0
                else:
                    added, removed = self._flush_batches(
                        batch_upserts,
                        batch_deletes,
                        rel,
                        generation,
                        line_num,
                        completed=True,
                        save_now=True,
                        started=started,
                        total_embedded_before=total_embedded,
                    )
                    total_embedded += added
                    total_tombstones += removed
                    since_checkpoint = 0
            finally:
                if downloaded_temp and path is not None:
                    path.unlink(missing_ok=True)

        intel: dict = {}
        intel_err = None
        try:
            intel = intelligence.refresh_intelligence(self.store._con, self.store._lock)
        except Exception as exc:
            intel_err = f"{type(exc).__name__}: {exc}"
            intel = {"error": intel_err}
        self._set_status(
            state="idle",
            pending_files=0,
            current_file=None,
            last_error=None,
            last_intelligence_error=intel_err,
            last_sync_at=time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        )
        return {
            "generation": generation,
            "embedded": total_embedded,
            "tombstones": total_tombstones,
            "intelligence": intel,
        }

    def _loop(self) -> None:
        while not self._stop.is_set():
            self._wakeup.clear()
            try:
                self.ingest_once(pull=True)
            except Exception as exc:
                self._set_status(state="error", last_error=f"{type(exc).__name__}: {exc}")
            self._wakeup.wait(timeout=self.settings.poll_interval_sec)
