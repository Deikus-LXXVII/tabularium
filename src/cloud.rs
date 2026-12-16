use crate::catalog;
use crate::config::SYNC_ZSTD_LEVEL;
use crate::db::{self, get_meta};
use crate::mirror::{self, open_index, sync_line, zlib_decompress};
use crate::pyjson;
use crate::storage::{now_ns, now_secs, walk_files};
use crate::zstd_compat;
use anyhow::{anyhow, bail, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub fn which(binary: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|dir| dir.join(binary)).find(|candidate| candidate.is_file())
}

pub fn resolve_rclone() -> Result<PathBuf> {
    if let Some(found) = which("rclone") {
        return Ok(found);
    }
    ["/opt/homebrew/bin/rclone", "/usr/local/bin/rclone", "/usr/bin/rclone"]
        .iter()
        .map(PathBuf::from)
        .find(|candidate| candidate.is_file())
        .ok_or_else(|| anyhow!("rclone binary not found"))
}

pub struct CommandOutput {
    pub code: i32,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

pub fn run_with_timeout(mut command: Command, timeout: Duration) -> Result<CommandOutput> {
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn()?;
    let mut stdout_pipe = child.stdout.take().ok_or_else(|| anyhow!("missing stdout"))?;
    let mut stderr_pipe = child.stderr.take().ok_or_else(|| anyhow!("missing stderr"))?;
    let stdout_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = std::io::Read::read_to_end(&mut stdout_pipe, &mut buf);
        buf
    });
    let stderr_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = std::io::Read::read_to_end(&mut stderr_pipe, &mut buf);
        buf
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("command timed out after {}s", timeout.as_secs());
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let stdout = stdout_thread.join().unwrap_or_default();
    let stderr = String::from_utf8_lossy(&stderr_thread.join().unwrap_or_default()).into_owned();
    Ok(CommandOutput { code: status.code().unwrap_or(-1), stdout, stderr })
}

fn head(text: &str, limit: usize) -> String {
    crate::text::char_prefix(text.trim(), limit).to_string()
}

pub fn list_remote_sizes(remote_dir: &str, timeout: u64) -> Result<HashMap<String, u64>> {
    let mut command = Command::new(resolve_rclone()?);
    command.args(["lsf", "-R", "--files-only", "--fast-list", "--format", "ps", remote_dir]);
    let output = run_with_timeout(command, Duration::from_secs(timeout))?;
    if output.code != 0 {
        bail!("rclone lsf failed ({}): {}", output.code, head(&output.stderr, 300));
    }
    let mut sizes = HashMap::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        if let Some((rel, raw_size)) = line.rsplit_once(';') {
            if let Ok(size) = raw_size.parse() {
                sizes.insert(rel.to_string(), size);
            }
        }
    }
    Ok(sizes)
}

fn dir_has_files(dir: &Path) -> bool {
    dir.is_dir() && !walk_files(dir).is_empty()
}

pub fn sync_to_remote(root: &Path, remote: &str, include_db: bool, include_packed: bool, timeout: u64) -> Result<Value> {
    if remote.is_empty() {
        bail!("remote is required (set TABULARIUM_REMOTE or pass --remote)");
    }
    let rclone = resolve_rclone()?;
    let remote_base = remote.trim_end_matches('/');
    let mut results = Map::new();
    results.insert("remote".into(), json!(remote_base));
    let mut targets = vec![("sync/chunks", root.join("sync").join("chunks"), true)];
    if include_db {
        targets.push(("sync/db", root.join("sync").join("db"), true));
    }
    if include_packed {
        targets.push(("packed", root.join("packed"), false));
    }
    for (rel, local_dir, immutable) in targets {
        if !dir_has_files(&local_dir) {
            results.insert(rel.into(), json!("empty"));
            continue;
        }
        let mut command = Command::new(&rclone);
        command.arg("copy").arg(&local_dir).arg(format!("{remote_base}/{rel}"));
        command.args([
            "--transfers",
            "4",
            "--drive-chunk-size",
            "64M",
            "--fast-list",
            "--contimeout",
            "15s",
            "--timeout",
            "60s",
        ]);
        if immutable {
            command.arg("--immutable");
        }
        let output = run_with_timeout(command, Duration::from_secs(timeout))?;
        if output.code != 0 {
            bail!("rclone copy {rel} failed ({}): {}", output.code, head(&output.stderr, 400));
        }
        results.insert(rel.into(), json!("ok"));
    }
    Ok(Value::Object(results))
}

fn record_remote(index: &Connection, rel_root: &str, remote_path: &str, size: u64, now: f64) -> Result<()> {
    index.execute(
        "insert or replace into remote_files values(?,?,?,?)",
        params![rel_root, remote_path, size as i64, now],
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn offload_to_remote(
    root: &Path,
    remote: &str,
    include_chunks: bool,
    include_db: bool,
    include_packed: bool,
    dry_run: bool,
    timeout: u64,
    skip_upload: bool,
) -> Result<Value> {
    if remote.is_empty() {
        bail!("remote is required (set TABULARIUM_REMOTE or pass --remote)");
    }
    let remote_base = remote.trim_end_matches('/');
    let mut synced = json!({});
    if !dry_run && !skip_upload {
        synced = sync_to_remote(root, remote_base, include_db, include_packed, timeout)?;
    }
    let mut targets = Vec::new();
    if include_chunks {
        targets.push(("sync/chunks", root.join("sync").join("chunks")));
    }
    if include_db {
        targets.push(("sync/db", root.join("sync").join("db")));
    }
    if include_packed {
        targets.push(("packed", root.join("packed")));
    }
    let index = open_index(root)?;
    let now = now_secs();
    let (mut pruned_files, mut pruned_bytes, mut unverified) = (0u64, 0u64, 0u64);
    for (subdir, local_base) in targets {
        if !local_base.is_dir() {
            continue;
        }
        let remote_sizes = list_remote_sizes(&format!("{remote_base}/{subdir}"), timeout.min(600))?;
        let mut folders: Vec<(PathBuf, Vec<PathBuf>)> = Vec::new();
        crate::storage::walk_dirs(&local_base, &mut |dir, files| folders.push((dir.to_path_buf(), files.to_vec())));
        for (folder, files) in folders {
            if files.is_empty() {
                continue;
            }
            let mut verified = Vec::new();
            let mut all_verified = true;
            for path in files {
                if !path.is_file() {
                    continue;
                }
                let rel_sub = path.strip_prefix(&local_base).map(|p| p.to_string_lossy().to_string()).unwrap_or_default();
                let size = fs::metadata(&path)?.len();
                if remote_sizes.get(&rel_sub) == Some(&size) {
                    verified.push((path, rel_sub, size));
                } else {
                    all_verified = false;
                    unverified += 1;
                }
            }
            let is_versions_dir = subdir == "packed" && folder.components().any(|c| c.as_os_str() == "versions.d");
            if is_versions_dir && !all_verified {
                continue;
            }
            for (path, rel_sub, size) in verified {
                if !dry_run {
                    record_remote(&index, &format!("{subdir}/{rel_sub}"), &format!("{remote_base}/{subdir}/{rel_sub}"), size, now)?;
                    fs::remove_file(&path)?;
                }
                pruned_files += 1;
                pruned_bytes += size;
            }
        }
    }
    Ok(json!({
        "remote": remote_base,
        "dry_run": dry_run,
        "synced": synced,
        "pruned_files": pruned_files,
        "pruned_mb": pyjson::float_value(pyjson::round_to(pruned_bytes as f64 / 1e6, 2)),
        "unverified_skipped": unverified,
    }))
}

struct PartWriter {
    tmp_path: PathBuf,
    target: PathBuf,
    encoder: zstd::stream::write::Encoder<'static, fs::File>,
    rows: u64,
}

impl PartWriter {
    fn open(tmp_dir: &Path, out_dir: &Path, name: &str, part: u32) -> Result<Self> {
        let tmp_path = tmp_dir.join(format!("{}.backfill.{name}.{part}.zst", std::process::id()));
        let target = out_dir.join(format!("part-{part:05}.jsonl.zst"));
        let encoder = zstd::stream::write::Encoder::new(fs::File::create(&tmp_path)?, SYNC_ZSTD_LEVEL)?;
        Ok(Self { tmp_path, target, encoder, rows: 0 })
    }

    fn close(self) -> Result<u64> {
        let file = self.encoder.finish()?;
        file.sync_all()?;
        drop(file);
        fs::rename(&self.tmp_path, &self.target)?;
        Ok(fs::metadata(&self.target)?.len())
    }
}

pub fn backfill_db_sync_segments(root: &Path, db_name: Option<&str>, batch_rows: u64) -> Result<Value> {
    let db_dir = root.join("db");
    if !db_dir.is_dir() {
        return Ok(json!({"exported_dbs": 0, "segments": 0, "rows": 0}));
    }
    let mut targets: Vec<PathBuf> = match db_name {
        Some(name) => vec![db_dir.join(format!("{name}.sqlite"))],
        None => fs::read_dir(&db_dir)?
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("sqlite"))
            .collect(),
    };
    targets.sort();
    let tmp_dir = root.join("tmp-backfill");
    fs::create_dir_all(&tmp_dir)?;
    let run_stamp = format!("backfill-{}-{:06}", mirror::utc_stamp(), now_ns() % 1_000_000);
    let (mut total_segments, mut total_rows, mut total_bytes) = (0u64, 0u64, 0u64);
    let outcome = (|| -> Result<()> {
        for db_path in targets {
            if !db_path.exists() {
                continue;
            }
            let name = db_path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
            let out_dir = root.join("sync").join("db").join(&name).join(&run_stamp);
            fs::create_dir_all(&out_dir)?;
            let con = db::open_ro(&db_path)?;
            let mut part = 0u32;
            let mut writer: Option<PartWriter> = None;
            let mut stmt = con.prepare("select tbl, key, sha, seen_at, row from versions order by tbl, key, sha")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                let blob: Option<Vec<u8>> = row.get(4)?;
                let Some(blob) = blob else { continue };
                if writer.is_none() {
                    part += 1;
                    writer = Some(PartWriter::open(&tmp_dir, &out_dir, &name, part)?);
                }
                let row_json = String::from_utf8(zlib_decompress(&blob)?)?;
                let line = sync_line(
                    &row.get::<_, String>(0)?,
                    &row.get::<_, String>(1)?,
                    &row.get::<_, String>(2)?,
                    &row.get::<_, String>(3)?,
                    &row_json,
                );
                let active = writer.as_mut().ok_or_else(|| anyhow!("writer missing"))?;
                active.encoder.write_all(line.as_bytes())?;
                active.rows += 1;
                total_rows += 1;
                if active.rows >= batch_rows {
                    if let Some(done) = writer.take() {
                        total_bytes += done.close()?;
                        total_segments += 1;
                    }
                }
            }
            if let Some(done) = writer.take() {
                total_bytes += done.close()?;
                total_segments += 1;
            }
            let index_path = root.join("index.sqlite");
            if index_path.exists() {
                let idx = db::open_rw(&index_path)?;
                idx.execute(
                    "create table if not exists db_sync_coverage(db text primary key, genesis int, dirty int, dirty_reason text, updated_at real)",
                    [],
                )?;
                idx.execute(
                    "insert into db_sync_coverage(db, genesis, dirty, dirty_reason, updated_at) values(?,0,0,'',?)
                     on conflict(db) do update set dirty=0, dirty_reason='', updated_at=excluded.updated_at",
                    params![name, now_secs()],
                )?;
            }
        }
        Ok(())
    })();
    if let Ok(entries) = fs::read_dir(&tmp_dir) {
        for entry in entries.flatten() {
            let _ = fs::remove_file(entry.path());
        }
    }
    outcome?;
    Ok(json!({
        "batch": run_stamp,
        "segments": total_segments,
        "rows": total_rows,
        "compressed_mb": pyjson::float_value(pyjson::round_to(total_bytes as f64 / 1e6, 2)),
    }))
}

fn count_suffix(dir: &Path, suffix: &str) -> usize {
    if !dir.is_dir() {
        return 0;
    }
    walk_files(dir).iter().filter(|p| p.to_string_lossy().ends_with(suffix)).count()
}

fn remote_count(index: &Connection, prefix: &str) -> Result<i64> {
    Ok(index.query_row(
        "select count(*) from remote_files where substr(relpath, 1, ?) = ?",
        params![prefix.chars().count() as i64, prefix],
        |row| row.get(0),
    )?)
}

fn free_bytes(path: &Path) -> u64 {
    let Ok(c_path) = std::ffi::CString::new(path.to_string_lossy().as_bytes()) else { return 0 };
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } != 0 {
        return 0;
    }
    stat.f_bavail as u64 * stat.f_frsize as u64
}

fn mb(bytes: u64) -> Value {
    pyjson::float_value(pyjson::round_to(bytes as f64 / 1e6, 2))
}

fn vacuum_if_room(con: &Connection, root: &Path, size_before: u64) -> Result<Option<&'static str>> {
    con.query_row("pragma wal_checkpoint(truncate)", [], |_| Ok(()))?;
    if free_bytes(root) as f64 > size_before as f64 * 1.15 {
        con.execute_batch("vacuum")?;
        Ok(None)
    } else {
        Ok(Some("insufficient free disk space"))
    }
}

pub fn thin_prune_local_data(root: &Path, vacuum: bool, dry_run: bool) -> Result<Value> {
    let index_path = root.join("index.sqlite");
    if !index_path.exists() {
        return Ok(json!({"dry_run": dry_run, "error": "index.sqlite not found", "freed_mb": 0.0}));
    }
    let cat_path = root.join("catalog.sqlite");
    let (mut last_seen_at, mut last_exported) = (String::new(), 0i64);
    if cat_path.exists() {
        let cat = db::open_ro(&cat_path)?;
        last_seen_at = get_meta(&cat, "last_t3_seen_at")?.unwrap_or_default();
        last_exported = get_meta(&cat, "last_exported_chunk_seq")?.and_then(|v| v.parse().ok()).unwrap_or(0);
    }
    let index = db::open_ro(&index_path)?;
    let mut db_results = Map::new();
    let mut skipped = Map::new();
    let (mut total_before, mut total_after) = (0u64, 0u64);
    let has_coverage = db::table_exists(&index, "db_sync_coverage")?;
    let db_dir = root.join("db");
    let mut db_paths: Vec<PathBuf> = fs::read_dir(&db_dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("sqlite"))
                .collect()
        })
        .unwrap_or_default();
    db_paths.sort();
    for db_path in db_paths {
        let name = db_path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        let pending = count_suffix(&root.join("sync").join("db").join(&name), ".jsonl.zst");
        if pending > 0 {
            skipped.insert(name, json!(format!("{pending} pending sync/db segments")));
            continue;
        }
        let mut genesis = false;
        if has_coverage {
            let coverage: Option<(i64, i64, Option<String>)> = index
                .query_row("select genesis, dirty, dirty_reason from db_sync_coverage where db=?", [&name], |row| {
                    Ok((row.get::<_, Option<i64>>(0)?.unwrap_or(0), row.get::<_, Option<i64>>(1)?.unwrap_or(0), row.get(2)?))
                })
                .optional()?;
            if let Some((cov_genesis, dirty, reason)) = coverage {
                if dirty != 0 {
                    let reason = reason.filter(|r| !r.is_empty()).unwrap_or_else(|| "segment write failed".into());
                    skipped.insert(name, json!(format!("dirty sync state ({reason}); run backfill-db-sync")));
                    continue;
                }
                genesis = cov_genesis != 0;
            }
        }
        if remote_count(&index, &format!("sync/db/{name}/"))? == 0 {
            skipped.insert(name, json!("no verified sync/db backup in remote_files"));
            continue;
        }
        if !genesis && remote_count(&index, &format!("sync/db/{name}/backfill-"))? == 0 {
            skipped.insert(name, json!("no verified backfill-db-sync segment in remote_files"));
            continue;
        }
        let is_catalog_source = name == "t3code" || name == "t3";
        if is_catalog_source && last_seen_at.is_empty() {
            skipped.insert(name, json!("catalog watermark not set"));
            continue;
        }
        let size_before = fs::metadata(&db_path)?.len();
        total_before += size_before;
        let con = db::open_rw(&db_path)?;
        let (count_sql, update_sql) = if is_catalog_source {
            (
                "select count(*) from versions where row is not null and seen_at < ?1",
                "update versions set row = null where row is not null and seen_at < ?1",
            )
        } else {
            (
                "select count(*) from versions where row is not null and ?1 = ?1",
                "update versions set row = null where row is not null and ?1 = ?1",
            )
        };
        let prunable: i64 = con.query_row(count_sql, [&last_seen_at], |row| row.get(0))?;
        let mut vacuum_skipped = None;
        if !dry_run && prunable > 0 {
            con.execute(update_sql, [&last_seen_at])?;
            if vacuum {
                vacuum_skipped = vacuum_if_room(&con, root, size_before)?;
            } else {
                con.query_row("pragma wal_checkpoint(truncate)", [], |_| Ok(()))?;
            }
        }
        drop(con);
        let size_after = fs::metadata(&db_path)?.len();
        total_after += size_after;
        let mut entry = Map::new();
        entry.insert("pruned_rows".into(), json!(prunable));
        entry.insert("before_mb".into(), mb(size_before));
        entry.insert("after_mb".into(), mb(size_after));
        if let Some(reason) = vacuum_skipped {
            entry.insert("vacuum_skipped".into(), json!(reason));
        }
        db_results.insert(name, Value::Object(entry));
    }
    let mut catalog_result = json!({"skipped": null});
    if cat_path.exists() {
        let pending_chunks = count_suffix(&root.join("sync").join("chunks"), ".jsonl.zst");
        let remote_chunks = remote_count(&index, "sync/chunks/")?;
        if pending_chunks > 0 {
            catalog_result = json!({"skipped": format!("{pending_chunks} pending sync/chunks segments")});
        } else if remote_chunks == 0 {
            catalog_result = json!({"skipped": "no verified sync/chunks backup in remote_files"});
        } else if last_exported <= 0 {
            catalog_result = json!({"skipped": "last_exported_chunk_seq is 0"});
        } else {
            let cat_before = fs::metadata(&cat_path)?.len();
            total_before += cat_before;
            let cat = catalog::open_catalog(root)?;
            let prunable_chunks: i64 = cat.query_row(
                "select count(*) from memory_chunks where seq <= ? and text != ''",
                [last_exported],
                |row| row.get(0),
            )?;
            let msg_count = db::count(&cat, "select count(*) from messages")?;
            let act_count = db::count(&cat, "select count(*) from actions")?;
            let mut vacuum_skipped = None;
            if !dry_run && (prunable_chunks > 0 || msg_count > 0 || act_count > 0) {
                cat.execute_batch("begin")?;
                cat.execute("update memory_chunks set text = '', output_tail = null, output_signals = null where seq <= ? and text != ''", [last_exported])?;
                cat.execute("delete from search_fts where rowid <= ?", [last_exported])?;
                cat.execute("delete from messages", [])?;
                cat.execute("delete from actions", [])?;
                cat.execute("insert or replace into meta values('thin_pruned_at', ?)", [mirror::utc_iso_precise()])?;
                cat.execute("insert or replace into meta values('thin_pruned_max_seq', ?)", [last_exported.to_string()])?;
                cat.execute_batch("commit")?;
                if vacuum {
                    vacuum_skipped = vacuum_if_room(&cat, root, cat_before)?;
                } else {
                    cat.query_row("pragma wal_checkpoint(truncate)", [], |_| Ok(()))?;
                }
            }
            drop(cat);
            let cat_after = fs::metadata(&cat_path)?.len();
            total_after += cat_after;
            let mut entry = Map::new();
            entry.insert("pruned_chunks".into(), json!(prunable_chunks));
            entry.insert("cleared_messages".into(), json!(msg_count));
            entry.insert("cleared_actions".into(), json!(act_count));
            entry.insert("before_mb".into(), mb(cat_before));
            entry.insert("after_mb".into(), mb(cat_after));
            if let Some(reason) = vacuum_skipped {
                entry.insert("vacuum_skipped".into(), json!(reason));
            }
            catalog_result = Value::Object(entry);
        }
    }
    Ok(json!({
        "dry_run": dry_run,
        "vacuum": vacuum,
        "dbs": db_results,
        "skipped_dbs": skipped,
        "catalog": catalog_result,
        "freed_mb": mb(total_before.saturating_sub(total_after)),
    }))
}

pub fn stream_remote_file(remote_path: &str, decompress_zst: bool) -> Result<Vec<u8>> {
    let mut command = Command::new(resolve_rclone()?);
    command.args(["cat", remote_path]);
    let output = run_with_timeout(command, Duration::from_secs(300))?;
    if output.code != 0 {
        bail!("rclone cat failed ({}): {}", output.code, head(&output.stderr, 300));
    }
    if decompress_zst {
        zstd_compat::decompress(&output.stdout)
    } else {
        Ok(output.stdout)
    }
}
