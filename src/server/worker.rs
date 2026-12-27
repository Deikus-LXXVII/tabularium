use crate::pyjson::{self, truthy};
use crate::redact::redact_secrets;
use crate::server::config::Settings;
use crate::server::embedder::Embedder;
use crate::server::intelligence;
use crate::server::store::MemoryStore;
use crate::storage::walk_files;
use crate::zstd_compat;
use anyhow::{bail, Result};
use serde_json::{json, Map, Value};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

type Discovery = (Option<String>, Vec<(String, Option<PathBuf>)>);

pub fn segment_sort_key(relpath: &str) -> (String, u8, String) {
    let parts: Vec<&str> = relpath.split('/').collect();
    let day = if parts.len() >= 2 { parts[parts.len() - 2].to_string() } else { String::new() };
    let name = parts.last().copied().unwrap_or("").to_string();
    (day, u8::from(name.starts_with("tombstones-")), name)
}

#[derive(Default)]
struct Signal {
    wake: bool,
    stop: bool,
}

pub struct SyncWorker {
    settings: Settings,
    store: Arc<MemoryStore>,
    embedder: Arc<dyn Embedder>,
    status: Mutex<Map<String, Value>>,
    signal: Mutex<Signal>,
    cond: Condvar,
    ingest_epoch: AtomicU64,
}

fn utc_now() -> String {
    crate::storage::utc_iso_seconds()
}

impl SyncWorker {
    pub fn new(settings: Settings, store: Arc<MemoryStore>, embedder: Arc<dyn Embedder>) -> Arc<Self> {
        let status = json!({
            "state": "starting",
            "last_sync_at": null,
            "last_error": null,
            "last_intelligence_error": null,
            "pending_files": 0,
            "current_file": null,
            "chunks_embedded_total": 0,
            "chunks_per_sec": 0.0,
        });
        Arc::new(Self {
            settings,
            store,
            embedder,
            status: Mutex::new(status.as_object().cloned().unwrap_or_default()),
            signal: Mutex::new(Signal::default()),
            cond: Condvar::new(),
            ingest_epoch: AtomicU64::new(0),
        })
    }

    pub fn status(&self) -> Map<String, Value> {
        self.status.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    pub fn ingest_epoch(&self) -> u64 {
        self.ingest_epoch.load(Ordering::SeqCst)
    }

    fn set_status(&self, updates: Value) {
        if let Value::Object(map) = updates {
            let mut status = self.status.lock().unwrap_or_else(|p| p.into_inner());
            status.extend(map);
        }
    }

    pub fn trigger_sync(&self) {
        let mut signal = self.signal.lock().unwrap_or_else(|p| p.into_inner());
        signal.wake = true;
        self.cond.notify_all();
    }

    pub fn stop(&self) {
        let mut signal = self.signal.lock().unwrap_or_else(|p| p.into_inner());
        signal.stop = true;
        self.cond.notify_all();
    }

    fn stopping(&self) -> bool {
        self.signal.lock().unwrap_or_else(|p| p.into_inner()).stop
    }

    pub fn start(self: &Arc<Self>) -> std::thread::JoinHandle<()> {
        let tmp = self.settings.data_dir.join("tmp");
        if let Ok(entries) = std::fs::read_dir(&tmp) {
            for entry in entries.flatten() {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        let worker = Arc::clone(self);
        std::thread::Builder::new()
            .name("tabularium-worker".into())
            .spawn(move || worker.run_loop())
            .unwrap_or_else(|err| panic!("cannot spawn worker thread: {err}"))
    }

    fn run_loop(&self) {
        loop {
            {
                let mut signal = self.signal.lock().unwrap_or_else(|p| p.into_inner());
                if signal.stop {
                    return;
                }
                signal.wake = false;
            }
            if let Err(err) = self.ingest_once(true) {
                self.set_status(json!({"state": "error", "last_error": err.to_string()}));
            }
            let signal = self.signal.lock().unwrap_or_else(|p| p.into_inner());
            let timeout = Duration::from_secs(self.settings.poll_interval_sec.max(1));
            let (signal, _) = self
                .cond
                .wait_timeout_while(signal, timeout, |s| !s.wake && !s.stop)
                .unwrap_or_else(|p| p.into_inner());
            if signal.stop {
                return;
            }
        }
    }

    fn rclone(&self) -> Result<Command> {
        let mut command = crate::cloud::rclone_command_for(&self.settings.rclone_bin)?;
        if !self.settings.rclone_config.is_empty() {
            command.args(["--config", &self.settings.rclone_config]);
        }
        Ok(command)
    }

    fn list_remote_files(&self) -> Result<Vec<String>> {
        let mut command = self.rclone()?;
        command.args(["lsf", "-R", "--files-only", "--fast-list", "--drive-pacer-min-sleep", "100ms", &self.settings.rclone_remote]);
        let output = crate::process::run_with_timeout(command, Duration::from_secs(180))?;
        if output.code != 0 {
            if output.stderr.to_lowercase().contains("directory not found") {
                return Ok(Vec::new());
            }
            bail!("rclone lsf failed ({}): {}", output.code, crate::text::char_prefix(output.stderr.trim(), 400));
        }
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::trim)
            .filter(|line| line.ends_with(".jsonl.zst"))
            .map(str::to_string)
            .collect())
    }

    fn download_remote_file(&self, relpath: &str) -> Result<PathBuf> {
        let tmp_dir = self.settings.data_dir.join("tmp");
        std::fs::create_dir_all(&tmp_dir)?;
        let name = Path::new(relpath).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let local = tmp_dir.join(name);
        let remote = format!("{}/{relpath}", self.settings.rclone_remote.trim_end_matches('/'));
        let mut command = self.rclone()?;
        command.args(["copyto", "--drive-pacer-min-sleep", "100ms", &remote]).arg(&local);
        let output = crate::process::run_with_timeout(command, Duration::from_secs(300));
        match output {
            Ok(out) if out.code == 0 => Ok(local),
            Ok(out) => {
                let _ = std::fs::remove_file(&local);
                bail!("rclone copyto failed ({}): {}", out.code, crate::text::char_prefix(out.stderr.trim(), 400))
            }
            Err(err) => {
                let _ = std::fs::remove_file(&local);
                Err(err)
            }
        }
    }

    fn discover_local(&self) -> Discovery {
        let root = self.settings.chunks_dir();
        let Ok(entries) = std::fs::read_dir(&root) else { return (None, Vec::new()) };
        let mut gens: Vec<String> = entries
            .flatten()
            .filter(|e| e.path().is_dir())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|name| name.starts_with("gen-"))
            .collect();
        gens.sort();
        let Some(latest) = gens.pop() else { return (None, Vec::new()) };
        let mut files: Vec<(String, Option<PathBuf>)> = walk_files(&root.join(&latest))
            .into_iter()
            .filter(|p| p.to_string_lossy().ends_with(".jsonl.zst"))
            .map(|p| (p.strip_prefix(&root).map(|r| r.to_string_lossy().to_string()).unwrap_or_default(), Some(p)))
            .collect();
        files.sort_by_key(|(rel, _)| segment_sort_key(rel));
        (Some(latest), files)
    }

    fn discover_remote(&self) -> Result<Discovery> {
        let relpaths = self.list_remote_files()?;
        let mut gens: Vec<String> = relpaths
            .iter()
            .filter(|p| p.starts_with("gen-") && p.contains('/'))
            .filter_map(|p| p.split('/').next().map(str::to_string))
            .collect();
        gens.sort();
        gens.dedup();
        let Some(latest) = gens.pop() else { return Ok((None, Vec::new())) };
        let prefix = format!("{latest}/");
        let mut files: Vec<String> = relpaths.into_iter().filter(|p| p.starts_with(&prefix)).collect();
        files.sort_by_key(|rel| segment_sort_key(rel));
        Ok((Some(latest), files.into_iter().map(|rel| (rel, None)).collect()))
    }

    fn reconcile_before_idle(&self) -> Result<()> {
        self.set_status(json!({"state": "reconciling", "last_error": null}));
        self.reconcile_missing_vectors()?;
        Ok(())
    }

    fn reconcile_missing_vectors(&self) -> Result<usize> {
        let mut repaired = 0;
        while !self.stopping() {
            let missing = self.store.missing_vector_records(self.settings.embed_batch_size.max(1))?;
            if missing.is_empty() {
                break;
            }
            let vectors = self.embedder.embed_passages(&missing)?;
            let seqs: Vec<i64> = missing.iter().filter_map(|r| r.get("seq").and_then(Value::as_i64)).collect();
            repaired += self.store.add_vectors_only(&seqs, &vectors)?;
        }
        if repaired > 0 {
            self.store.save_vectors()?;
            self.ingest_epoch.fetch_add(1, Ordering::SeqCst);
        }
        Ok(repaired)
    }

    #[allow(clippy::too_many_arguments)]
    fn flush(
        &self,
        upserts: &mut Vec<Map<String, Value>>,
        deletes: &mut Vec<Map<String, Value>>,
        rel: &str,
        generation: &str,
        line: usize,
        completed: bool,
        save_now: bool,
        started: Instant,
        embedded_before: usize,
    ) -> Result<(usize, usize)> {
        let mut added = 0;
        let mut removed = 0;
        if !upserts.is_empty() {
            let vectors = self.embedder.embed_passages(upserts)?;
            added = self.store.upsert_batch(upserts, &vectors)?;
            upserts.clear();
            let elapsed = started.elapsed().as_secs_f64().max(0.001);
            let mut status = self.status.lock().unwrap_or_else(|p| p.into_inner());
            let total = status.get("chunks_embedded_total").and_then(Value::as_u64).unwrap_or(0) + added as u64;
            status.insert("chunks_embedded_total".into(), json!(total));
            status.insert("chunks_per_sec".into(), pyjson::float_value(pyjson::round_to((embedded_before + added) as f64 / elapsed, 2)));
        }
        if !deletes.is_empty() {
            removed = self.store.apply_tombstones(deletes)?;
            deletes.clear();
        }
        if added > 0 || removed > 0 {
            self.ingest_epoch.fetch_add(1, Ordering::SeqCst);
        }
        if save_now || completed {
            self.store.save_vectors()?;
            self.store.set_file_progress(rel, generation, line, completed)?;
        }
        Ok((added, removed))
    }

    pub fn ingest_once(&self, pull: bool) -> Result<Value> {
        self.set_status(json!({"state": "listing", "last_error": null}));
        let use_remote = pull && !self.settings.rclone_remote.is_empty();
        let (generation, items) = if use_remote { self.discover_remote()? } else { self.discover_local() };
        let Some(generation) = generation.filter(|_| !items.is_empty()) else {
            self.reconcile_before_idle()?;
            self.set_status(json!({"state": "idle", "pending_files": 0, "current_file": null, "last_sync_at": utc_now()}));
            return Ok(json!({"generation": null, "embedded": 0, "tombstones": 0}));
        };
        let replaced_generation = self.store.get_meta("active_generation")?;
        if !self.store.ensure_generation(&generation)? {
            self.reconcile_before_idle()?;
            self.set_status(json!({"state": "idle", "pending_files": 0, "current_file": null}));
            return Ok(json!({"generation": generation, "skipped": "older generation"}));
        }
        if replaced_generation.as_deref().is_some_and(|previous| previous != generation) {
            self.ingest_epoch.fetch_add(1, Ordering::SeqCst);
        }
        self.set_status(json!({"state": "reconciling", "last_error": null}));
        self.reconcile_missing_vectors()?;
        let mut pending = Vec::new();
        for (rel, path) in items {
            let (done, completed) = self.store.get_file_progress(&rel)?;
            if !completed {
                pending.push((rel, path, done));
            }
        }
        self.set_status(json!({"state": if pending.is_empty() { "idle" } else { "indexing" }, "pending_files": pending.len()}));
        let started = Instant::now();
        let (mut total_embedded, mut total_tombstones) = (0usize, 0usize);
        let pending_count = pending.len();
        for (idx, (rel, local, done_lines)) in pending.into_iter().enumerate() {
            if self.stopping() {
                break;
            }
            self.set_status(json!({"current_file": rel, "pending_files": pending_count - idx}));
            let downloaded = local.is_none();
            let path = match local {
                Some(path) => path,
                None => {
                    self.set_status(json!({"state": "downloading", "current_file": rel}));
                    self.download_remote_file(&rel)?
                }
            };
            let outcome = self.ingest_file(&rel, &path, &generation, done_lines, started, &mut total_embedded, &mut total_tombstones);
            if downloaded {
                let _ = std::fs::remove_file(&path);
            }
            outcome?;
        }
        let (intel, intel_err) = match intelligence::refresh_intelligence(&self.store) {
            Ok(value) => (value, Value::Null),
            Err(err) => {
                let message = err.to_string();
                (json!({"error": message}), json!(message))
            }
        };
        self.store.truncate_wal()?;
        self.set_status(json!({
            "state": "idle",
            "pending_files": 0,
            "current_file": null,
            "last_error": null,
            "last_intelligence_error": intel_err,
            "last_sync_at": utc_now(),
        }));
        Ok(json!({"generation": generation, "embedded": total_embedded, "tombstones": total_tombstones, "intelligence": intel}))
    }

    #[allow(clippy::too_many_arguments)]
    fn ingest_file(
        &self,
        rel: &str,
        path: &Path,
        generation: &str,
        done_lines: usize,
        started: Instant,
        total_embedded: &mut usize,
        total_tombstones: &mut usize,
    ) -> Result<()> {
        self.set_status(json!({"state": "indexing", "current_file": rel}));
        let reader = BufReader::new(zstd_compat::open_read(path)?);
        let mut upserts = Vec::new();
        let mut deletes = Vec::new();
        let mut since_checkpoint = 0;
        let mut line_num = 0;
        for raw in reader.lines() {
            let raw = raw?;
            let stripped = raw.trim();
            if stripped.is_empty() {
                continue;
            }
            line_num += 1;
            if line_num <= done_lines {
                continue;
            }
            if self.stopping() {
                self.flush(&mut upserts, &mut deletes, rel, generation, line_num - 1, false, true, started, *total_embedded)?;
                return Ok(());
            }
            let Some(Value::Object(mut rec)) = pyjson::parse(stripped) else { continue };
            if rec.get("op").and_then(Value::as_str) == Some("delete") {
                deletes.push(rec);
            } else {
                if !rec.get("generation").is_some_and(truthy) {
                    rec.insert("generation".into(), json!(generation));
                }
                if let Some(Value::String(text)) = rec.get("text") {
                    if !text.is_empty() {
                        let cleaned = redact_secrets(text);
                        rec.insert("text".into(), json!(cleaned));
                    }
                }
                upserts.push(rec);
            }
            since_checkpoint += 1;
            if upserts.len() >= self.settings.embed_batch_size.max(1) {
                let save_now = since_checkpoint >= self.settings.checkpoint_every;
                let (added, removed) =
                    self.flush(&mut upserts, &mut deletes, rel, generation, line_num, false, save_now, started, *total_embedded)?;
                *total_embedded += added;
                *total_tombstones += removed;
                if save_now {
                    since_checkpoint = 0;
                }
            } else if deletes.len() >= 200 {
                let (added, removed) =
                    self.flush(&mut upserts, &mut deletes, rel, generation, line_num, false, true, started, *total_embedded)?;
                *total_embedded += added;
                *total_tombstones += removed;
                since_checkpoint = 0;
            }
        }
        let (added, removed) = self.flush(&mut upserts, &mut deletes, rel, generation, line_num, true, true, started, *total_embedded)?;
        *total_embedded += added;
        *total_tombstones += removed;
        Ok(())
    }
}
