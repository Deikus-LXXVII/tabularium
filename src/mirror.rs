use crate::config::{
    self, DbSource, FileSource, FORNAX_SOURCE, FSYNC_FILES, FULL_SCAN_EVERY, MARK_COLUMNS, PACK_EVERY, SYNC_ZSTD_LEVEL,
};
use crate::db::{self, column_names};
use crate::fnmatch::any_match;
use crate::lock;
use crate::pyjson::{self, Style};
use crate::redact::{is_binary_sample, is_secret_filename, redact_bytes, redact_json_row};
use crate::storage::{self, mtime_ns, now_ns, now_secs, same_stat};
use crate::zstd_compat;
use anyhow::{anyhow, bail, Result};
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use flate2::Compression;
use rusqlite::types::Value as SqlValue;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use sha1::{Digest, Sha1};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub const STREAM_REDACT_CHUNK_BYTES: usize = 4 << 20;
pub const STREAM_REDACT_OVERLAP_BYTES: usize = 4096;
const MAX_STREAM_CARRY_BYTES: usize = 1 << 20;
const MAX_TOKEN_WALKBACK_BYTES: usize = 262_144;

pub fn open_index(root: &Path) -> Result<Connection> {
    let con = db::open_rw(&root.join("index.sqlite"))?;
    con.execute_batch(
        "create table if not exists files(store text, relpath text, size int, mtime_ns int, kept int,
                                          primary key(store, relpath));
         create table if not exists db_state(name text primary key, stamp text, full_at real);
         create table if not exists marks(db text, tbl text, mark, primary key(db, tbl));
         create table if not exists runs(started real, seconds real, stats text);
         create table if not exists db_stats(name text primary key, row_count int, version_count int, updated_at real);
         create table if not exists remote_files(relpath text primary key, remote_path text, size int, uploaded_at real);
         create table if not exists db_sync_coverage(db text primary key, genesis int, dirty int, dirty_reason text, updated_at real);",
    )?;
    Ok(con)
}

pub fn ensure_archive_db_schema(arc: &Connection) -> Result<()> {
    arc.execute_batch(
        "create table if not exists versions(tbl text, key text, sha text, seen_at text, row blob,
                                              primary key(tbl, key, sha)) without rowid;
         create index if not exists versions_key_idx on versions(tbl, key, sha);
         create index if not exists versions_seen_idx on versions(seen_at);",
    )?;
    Ok(())
}

pub fn zlib_compress(data: &[u8]) -> Result<Vec<u8>> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::new(6));
    encoder.write_all(data)?;
    Ok(encoder.finish()?)
}

pub fn zlib_decompress(data: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    ZlibDecoder::new(data).read_to_end(&mut out)?;
    Ok(out)
}

pub fn read_row(blob: &[u8]) -> Result<Value> {
    Ok(serde_json::from_slice(&zlib_decompress(blob)?)?)
}

fn rfind_newline(data: &[u8], start: usize, end: usize) -> Option<usize> {
    let end = end.min(data.len());
    if start >= end {
        return None;
    }
    memchr::memrchr(b'\n', &data[start..end]).map(|pos| start + pos)
}

fn is_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b'+' | b'/' | b'=' | b':' | b'@')
}

fn adjust_for_open_pem(window: &[u8], cut: usize) -> (usize, bool) {
    let prefix = &window[..cut];
    let Some(begin_pos) = memchr::memmem::rfind(prefix, b"-----BEGIN ") else {
        return (cut, false);
    };
    let tail = &prefix[begin_pos..];
    if memchr::memmem::find(tail, b"-----END ").is_some() {
        return (cut, false);
    }
    let looks_private = memchr::memmem::find(tail, b"PRIVATE KEY").is_some() || tail.len() <= 128;
    if !looks_private {
        return (cut, false);
    }
    if window.len().saturating_sub(begin_pos) <= MAX_STREAM_CARRY_BYTES && begin_pos > 0 {
        (begin_pos, false)
    } else {
        (cut, true)
    }
}

fn choose_raw_cut(window: &[u8]) -> (usize, bool) {
    let len = window.len();
    let tail_start = len.saturating_sub(STREAM_REDACT_OVERLAP_BYTES);
    let cut = if let Some(nl) = rfind_newline(window, tail_start, len) {
        nl + 1
    } else {
        let sep_start = len.saturating_sub(STREAM_REDACT_OVERLAP_BYTES * 4);
        let mut found = None;
        for idx in (sep_start..tail_start).rev() {
            if matches!(window[idx], b'\n' | b'\r' | b'}' | b']' | b',' | b';') {
                found = Some(idx + 1);
                break;
            }
        }
        if let Some(pos) = found {
            pos
        } else {
            let mut pos = tail_start;
            let min_cut = pos.saturating_sub(MAX_TOKEN_WALKBACK_BYTES);
            while pos > min_cut && is_token_byte(window[pos - 1]) {
                pos -= 1;
            }
            if pos == 0 {
                tail_start
            } else {
                pos
            }
        }
    };
    let (adjusted, entered_open_pem) = adjust_for_open_pem(window, cut);
    if adjusted == 0 && !entered_open_pem {
        (tail_start, false)
    } else {
        (adjusted, entered_open_pem)
    }
}

fn consume_open_pem(window: &[u8]) -> Option<usize> {
    let end_pos = memchr::memmem::find(window, b"-----END ")?;
    let after_end = &window[end_pos..];
    if let Some(nl) = memchr::memchr(b'\n', after_end) {
        Some(end_pos + nl + 1)
    } else {
        memchr::memmem::find(&after_end[9..], b"-----").map(|dashes| end_pos + 9 + dashes + 5)
    }
}

pub fn stream_redact_to_file(src: &mut dyn Read, dst_tmp: &Path) -> Result<u64> {
    let mut total_written = 0u64;
    let mut carry: Vec<u8> = Vec::new();
    let mut in_open_pem = false;
    let mut out = File::create(dst_tmp)?;
    let mut chunk = vec![0u8; STREAM_REDACT_CHUNK_BYTES];
    loop {
        let read = storage::read_up_to(src, &mut chunk)?;
        if read == 0 {
            break;
        }
        let eof = read < chunk.len();
        let mut window = std::mem::take(&mut carry);
        window.extend_from_slice(&chunk[..read]);
        if in_open_pem {
            if let Some(resume) = consume_open_pem(&window) {
                in_open_pem = false;
                window = window[resume..].to_vec();
            } else if eof {
                carry.clear();
                break;
            } else {
                let keep = window.len().min(128);
                carry = window[window.len() - keep..].to_vec();
                continue;
            }
        }
        if eof {
            carry = window;
            break;
        }
        if window.len() > STREAM_REDACT_OVERLAP_BYTES {
            let (cut, entered_pem) = choose_raw_cut(&window);
            let scrubbed = redact_bytes(&window[..cut]);
            out.write_all(&scrubbed)?;
            total_written += scrubbed.len() as u64;
            carry = window[cut..].to_vec();
            in_open_pem = entered_pem;
        } else {
            carry = window;
        }
    }
    if !carry.is_empty() && !in_open_pem {
        let tail = redact_bytes(&carry);
        out.write_all(&tail)?;
        total_written += tail.len() as u64;
    }
    out.flush()?;
    if *FSYNC_FILES {
        out.sync_all()?;
    }
    Ok(total_written)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ArchiveOutcome {
    New,
    Grown,
    Replaced,
    Busy,
    Unchanged,
}

impl ArchiveOutcome {
    fn key(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Grown => "grown",
            Self::Replaced => "replaced",
            Self::Busy => "busy",
            Self::Unchanged => "unchanged",
        }
    }
}

pub fn archive_file(
    src_path: &Path,
    dst: &Path,
    root: &Path,
    store: &str,
    rel: &str,
    redact_ingest: bool,
) -> Result<(ArchiveOutcome, fs::Metadata, u64)> {
    let mut src = File::open(src_path)?;
    let st = src.metadata()?;
    let mut head = vec![0u8; 8192];
    let head_len = storage::read_up_to(&mut src, &mut head)?;
    src.seek(SeekFrom::Start(0))?;
    let tmp = root.join("tmp").join(format!("{}.part", std::process::id()));
    if redact_ingest && !is_binary_sample(&head[..head_len]) {
        let written = stream_redact_to_file(&mut src, &tmp)?;
        if !same_stat(&src.metadata()?, &st) {
            let _ = fs::remove_file(&tmp);
            return Ok((ArchiveOutcome::Busy, st, 0));
        }
        let replaced = dst.exists();
        if replaced {
            if fs::metadata(dst)?.len() == written && storage::sha_file(dst)? == storage::sha_file(&tmp)? {
                fs::remove_file(&tmp)?;
                return Ok((ArchiveOutcome::Unchanged, st, written));
            }
            storage::keep_version(root, store, rel, dst)?;
        }
        fs::rename(&tmp, dst)?;
        let outcome = if replaced { ArchiveOutcome::Replaced } else { ArchiveOutcome::New };
        return Ok((outcome, st, written));
    }
    if dst.exists() {
        let dst_meta = fs::metadata(dst)?;
        let old_size = dst_meta.len();
        if st.len() >= old_size
            && std::os::unix::fs::MetadataExt::nlink(&dst_meta) == 1
            && storage::starts_with(&mut src, dst, old_size)?
        {
            storage::fsync_write(dst, true, &mut src)?;
            if !same_stat(&src.metadata()?, &st) || fs::metadata(dst)?.len() != st.len() {
                fs::OpenOptions::new().write(true).open(dst)?.set_len(old_size)?;
                return Ok((ArchiveOutcome::Busy, st, old_size));
            }
            let size = st.len();
            return Ok((ArchiveOutcome::Grown, st, size));
        }
        src.seek(SeekFrom::Start(0))?;
    }
    storage::fsync_write(&tmp, false, &mut src)?;
    if !same_stat(&src.metadata()?, &st) || fs::metadata(&tmp)?.len() != st.len() {
        fs::remove_file(&tmp)?;
        return Ok((ArchiveOutcome::Busy, st, 0));
    }
    let replaced = dst.exists();
    if replaced {
        storage::keep_version(root, store, rel, dst)?;
    }
    fs::rename(&tmp, dst)?;
    let size = st.len();
    Ok((if replaced { ArchiveOutcome::Replaced } else { ArchiveOutcome::New }, st, size))
}

fn walk_source(dir: &Path, base: &Path, prune: &[String], out: &mut Vec<(PathBuf, String, String)>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    let mut subdirs = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let path = entry.path();
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_dir() {
            if !any_match(&name, prune) {
                subdirs.push(path);
            }
        } else {
            let rel = path.strip_prefix(base).map(|r| r.to_string_lossy().to_string()).unwrap_or_default();
            out.push((path, rel, name));
        }
    }
    for sub in subdirs {
        walk_source(&sub, base, prune, out);
    }
}

pub fn archive_files(source: &FileSource, root: &Path, index: &Connection, redact_ingest: bool) -> Result<Value> {
    let mut stats: Map<String, Value> = ["new", "grown", "replaced", "busy", "skipped_secrets", "errors"]
        .iter()
        .map(|key| (key.to_string(), json!(0)))
        .collect();
    if !source.root.is_dir() {
        return Ok(Value::Object(stats));
    }
    let tmp_dir = root.join("tmp");
    fs::create_dir_all(&tmp_dir)?;
    for leftover in fs::read_dir(&tmp_dir)?.flatten() {
        let _ = fs::remove_file(leftover.path());
    }
    let mut known: HashMap<String, (i64, i64)> = HashMap::new();
    {
        let mut stmt = index.prepare("select relpath, size, mtime_ns from files where store=?")?;
        let rows = stmt.query_map([&source.name], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?, row.get::<_, Option<i64>>(2)?))
        })?;
        for row in rows {
            let (rel, size, mtime) = row?;
            known.insert(rel, (size.unwrap_or(-1), mtime.unwrap_or(-1)));
        }
    }
    let mut remote_packed: HashMap<String, String> = HashMap::new();
    {
        let mut stmt = index.prepare(
            "select relpath, remote_path from remote_files where substr(relpath, 1, 15) = 'packed/files.d/'",
        )?;
        let rows = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?;
        for row in rows {
            let (rel, remote) = row?;
            remote_packed.insert(rel, remote);
        }
    }
    let mut entries = Vec::new();
    walk_source(&source.root, &source.root, &source.prune, &mut entries);
    let bump = |stats: &mut Map<String, Value>, key: &str| {
        let current = stats.get(key).and_then(Value::as_i64).unwrap_or(0);
        stats.insert(key.to_string(), json!(current + 1));
    };
    for (src, rel, name) in entries {
        if redact_ingest && is_secret_filename(&name) {
            bump(&mut stats, "skipped_secrets");
            continue;
        }
        if any_match(&name, &source.skip) {
            continue;
        }
        if !source.only.is_empty() && !any_match(&name, &source.only) {
            continue;
        }
        let outcome = (|| -> Result<Option<ArchiveOutcome>> {
            let lst = fs::symlink_metadata(&src)?;
            if !lst.file_type().is_file() {
                return Ok(None);
            }
            let dst = root.join("files").join(&source.name).join(&rel);
            let packed_rel = storage::packed_path(root, &dst)?
                .strip_prefix(root)
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default();
            let is_remote_packed = remote_packed.contains_key(&packed_rel);
            if let Some(&(size, mtime)) = known.get(&rel) {
                let same = size == lst.len() as i64 && mtime == mtime_ns(&lst);
                if same && (storage::kept_somewhere(root, &dst) || is_remote_packed) {
                    return Ok(None);
                }
            }
            storage::make_room(root, &source.name, &rel)?;
            if !dst.exists() && storage::packed_path(root, &dst)?.exists() {
                storage::unpack(root, &dst)?;
            } else if !dst.exists() && is_remote_packed {
                let restored = crate::cloud::stream_remote_file(&remote_packed[&packed_rel], true)?;
                fs::create_dir_all(dst.parent().unwrap_or(root))?;
                storage::write_bytes_synced(&dst, &restored)?;
                index.execute("delete from remote_files where relpath=?", [&packed_rel])?;
                remote_packed.remove(&packed_rel);
            }
            fs::create_dir_all(dst.parent().unwrap_or(root))?;
            let (kind, st, kept) = archive_file(&src, &dst, root, &source.name, &rel, redact_ingest)?;
            if kind != ArchiveOutcome::Busy {
                index.execute(
                    "insert or replace into files values(?,?,?,?,?)",
                    params![source.name, rel, st.len() as i64, mtime_ns(&st), kept as i64],
                )?;
            }
            Ok(Some(kind))
        })();
        match outcome {
            Ok(Some(kind)) => {
                if stats.contains_key(kind.key()) {
                    bump(&mut stats, kind.key());
                }
            }
            Ok(None) => {}
            Err(err) => {
                bump(&mut stats, "errors");
                eprintln!("{}/{rel}: {err}", source.name);
            }
        }
    }
    Ok(Value::Object(stats))
}

fn wanted(source: &DbSource, table: &str) -> bool {
    any_match(table, &source.tables) && !any_match(table, &source.skip)
}

fn is_event_driven_table(source: &DbSource, table: &str) -> bool {
    source.event_driven_tables.is_empty() || any_match(table, &source.event_driven_tables)
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn mark_column(con: &Connection, table: &str, source: &DbSource) -> Result<Option<String>> {
    if let Some((_, col)) = source.marks.iter().find(|(tbl, _)| tbl == table) {
        return Ok(Some(col.clone()));
    }
    let names = column_names(con, table)?;
    Ok(MARK_COLUMNS.iter().find(|col| names.iter().any(|n| n == *col)).map(|c| c.to_string()))
}

struct ColumnInfo {
    name: String,
    pk: i64,
}

fn table_columns(con: &Connection, table: &str) -> Result<Vec<ColumnInfo>> {
    let mut stmt = con.prepare(&format!("pragma table_info({})", quote_ident(table)))?;
    let cols = stmt
        .query_map([], |row| Ok(ColumnInfo { name: row.get(1)?, pk: row.get(5)? }))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(cols)
}

fn primary_key_columns(cols: &[ColumnInfo]) -> Vec<String> {
    let mut keyed: Vec<&ColumnInfo> = cols.iter().filter(|c| c.pk > 0).collect();
    keyed.sort_by_key(|c| c.pk);
    keyed.iter().map(|c| c.name.clone()).collect()
}

fn has_leading_index(con: &Connection, table: &str, column: &str) -> Result<bool> {
    let cols = table_columns(con, table)?;
    if !cols.iter().any(|c| c.name == column) {
        return Ok(false);
    }
    if primary_key_columns(&cols).first().map(String::as_str) == Some(column) {
        return Ok(true);
    }
    let mut stmt = con.prepare(&format!("pragma index_list({})", quote_ident(table)))?;
    let indexes = stmt.query_map([], |row| row.get::<_, String>(1))?.collect::<rusqlite::Result<Vec<_>>>()?;
    for idx_name in indexes {
        let mut info = con.prepare(&format!("pragma index_info({})", quote_ident(&idx_name)))?;
        let idx_cols =
            info.query_map([], |row| row.get::<_, Option<String>>(2))?.collect::<rusqlite::Result<Vec<_>>>()?;
        if idx_cols.first().and_then(|c| c.as_deref()) == Some(column) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn row_query(con: &Connection, table: &str, omitted: &[String]) -> Result<String> {
    let cols = table_columns(con, table)?;
    let pk = primary_key_columns(&cols);
    let key = if pk.is_empty() {
        "rowid".to_string()
    } else {
        format!("json_array({})", pk.iter().map(|c| quote_ident(c)).collect::<Vec<_>>().join(", "))
    };
    let fields = cols
        .iter()
        .filter(|c| !omitted.contains(&c.name))
        .map(|c| {
            let quoted = quote_ident(&c.name);
            format!("'{}', case typeof({quoted}) when 'blob' then hex({quoted}) else {quoted} end", c.name)
        })
        .collect::<Vec<_>>()
        .join(", ");
    Ok(format!("select cast({key} as text), json_object({fields}) from {}", quote_ident(table)))
}

fn db_stamp(path: &Path) -> String {
    let wal = PathBuf::from(format!("{}-wal", path.display()));
    [path.to_path_buf(), wal]
        .iter()
        .filter_map(|candidate| fs::metadata(candidate).ok())
        .map(|meta| format!("{}:{}", meta.len(), mtime_ns(&meta)))
        .collect::<Vec<_>>()
        .join("|")
}

fn get_mark(index: &Connection, db: &str, table: &str) -> Result<Option<SqlValue>> {
    Ok(index
        .query_row("select mark from marks where db=? and tbl=?", [db, table], |row| row.get::<_, SqlValue>(0))
        .optional()?)
}

fn detect_touched_threads(
    src: &Connection,
    source: &DbSource,
    tables: &[String],
    index: &Connection,
    full_due: bool,
) -> Result<(Option<HashSet<String>>, Option<SqlValue>)> {
    let Some(event_table) = source.event_table.as_deref() else { return Ok((None, None)) };
    if full_due || !tables.iter().any(|t| t == event_table) {
        return Ok((None, None));
    }
    let Some(event_col) = mark_column(src, event_table, source)? else { return Ok((None, None)) };
    let event_mark = match get_mark(index, &source.name, event_table)? {
        Some(SqlValue::Null) | None => return Ok((None, None)),
        Some(mark) => mark,
    };
    let table_q = quote_ident(event_table);
    let col_q = quote_ident(&event_col);
    let still_present = src
        .query_row(&format!("select 1 from {table_q} where {col_q} = ?"), [&event_mark], |_| Ok(()))
        .optional()?;
    if still_present.is_none() {
        return Ok((None, None));
    }
    let snapshot_max: SqlValue = src.query_row(&format!("select max({col_q}) from {table_q}"), [], |row| row.get(0))?;
    if snapshot_max == SqlValue::Null {
        return Ok((None, None));
    }
    let mut touched = HashSet::new();
    {
        let mut stmt = src.prepare(&format!(
            "select distinct stream_id from {table_q} where {col_q} > ? and {col_q} <= ? and aggregate_kind = ?"
        ))?;
        let rows = stmt.query_map(params![event_mark, snapshot_max, "thread"], |row| row.get::<_, Option<String>>(0))?;
        for row in rows {
            if let Some(id) = row? {
                touched.insert(id);
            }
        }
    }
    if let Some(active_query) = &source.active_threads_query {
        if let Ok(mut stmt) = src.prepare(active_query) {
            if let Ok(rows) = stmt.query_map([], |row| row.get::<_, Option<String>>(0)) {
                for id in rows.flatten().flatten() {
                    touched.insert(id);
                }
            }
        }
    }
    Ok((Some(touched), Some(snapshot_max)))
}

pub struct SyncRecord {
    pub table: String,
    pub key: String,
    pub sha: String,
    pub seen_at: String,
    pub row_json: String,
}

pub fn sync_line(table: &str, key: &str, sha: &str, seen_at: &str, row_json: &str) -> String {
    format!(
        "{{\"tbl\":{},\"key\":{},\"sha\":{},\"seen_at\":{},\"row\":{}}}\n",
        pyjson::ascii_str(table),
        pyjson::ascii_str(key),
        pyjson::ascii_str(sha),
        pyjson::ascii_str(seen_at),
        row_json
    )
}

pub fn utc_stamp() -> String {
    chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string()
}

pub fn utc_day() -> String {
    chrono::Utc::now().format("%Y-%m-%d").to_string()
}

pub fn utc_iso_seconds() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

pub fn utc_iso_precise() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
}

pub fn write_db_sync_segment(root: &Path, db_name: &str, records: &[SyncRecord]) -> Result<Option<String>> {
    if records.is_empty() {
        return Ok(None);
    }
    let out_dir = root.join("sync").join("db").join(db_name).join(utc_day());
    fs::create_dir_all(&out_dir)?;
    let stamp = format!("{}-{}-{:06}", utc_stamp(), std::process::id(), now_ns() % 1_000_000);
    let tmp_dir = root.join("tmp");
    fs::create_dir_all(&tmp_dir)?;
    let tmp_path = tmp_dir.join(format!("{stamp}.{db_name}.dbseg.zst"));
    let target = out_dir.join(format!("{stamp}.jsonl.zst"));
    let written = zstd_compat::write_file(&tmp_path, SYNC_ZSTD_LEVEL, |out| {
        for rec in records {
            out.write_all(sync_line(&rec.table, &rec.key, &rec.sha, &rec.seen_at, &rec.row_json).as_bytes())?;
        }
        Ok(())
    })
    .and_then(|_| Ok(fs::rename(&tmp_path, &target)?));
    let _ = fs::remove_file(&tmp_path);
    written?;
    Ok(Some(target.strip_prefix(root).map(|p| p.to_string_lossy().to_string()).unwrap_or_default()))
}

fn update_db_stats_cache(
    index: &Connection,
    arc: &Connection,
    db_name: &str,
    prior: Option<(i64, i64)>,
    added_versions: i64,
    added_new_keys: i64,
) -> Result<()> {
    let (keys, versions) = match prior {
        None => {
            let (versions, keys): (i64, i64) =
                arc.query_row("select count(*), count(distinct tbl || key) from versions", [], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?;
            (keys, versions)
        }
        Some((row_count, version_count)) => (row_count + added_new_keys, version_count + added_versions),
    };
    index.execute("insert or replace into db_stats values(?,?,?,?)", params![db_name, keys, versions, now_secs()])?;
    Ok(())
}

fn mark_coverage_dirty(index: &Connection, db_name: &str, reason: &str) -> Result<()> {
    index.execute(
        "insert into db_sync_coverage(db, genesis, dirty, dirty_reason, updated_at) values(?,0,1,?,?)
         on conflict(db) do update set dirty=1, dirty_reason=excluded.dirty_reason, updated_at=excluded.updated_at",
        params![db_name, reason, now_secs()],
    )?;
    Ok(())
}

struct TablePlan {
    col: Option<String>,
    mark: Option<SqlValue>,
    use_thread_filter: bool,
    full: bool,
    upper_bound: Option<SqlValue>,
    new_mark: Option<SqlValue>,
}

fn collect_rows(
    src: &Connection,
    base_query: &str,
    plan: &TablePlan,
    touched: Option<&HashSet<String>>,
    visit: &mut dyn FnMut(String, String) -> Result<()>,
) -> Result<()> {
    let mut run = |sql: &str, args: Vec<SqlValue>| -> Result<()> {
        let mut stmt = src.prepare(sql)?;
        let mut rows = stmt.query(params_from_iter(args.iter()))?;
        while let Some(row) = rows.next()? {
            let key: Option<String> = row.get(0)?;
            let json_text: Option<String> = row.get(1)?;
            visit(key.unwrap_or_default(), json_text.unwrap_or_default())?;
        }
        Ok(())
    };
    if plan.use_thread_filter {
        let Some(threads) = touched else { return Ok(()) };
        let mut thread_list: Vec<&String> = threads.iter().collect();
        thread_list.sort();
        for batch in thread_list.chunks(200) {
            let placeholders = vec!["?"; batch.len()].join(",");
            let args = batch.iter().map(|t| SqlValue::Text((*t).clone())).collect();
            run(&format!("{base_query} where \"thread_id\" in ({placeholders})"), args)?;
        }
        return Ok(());
    }
    if let (false, Some(col), Some(mark)) = (plan.full, plan.col.as_ref(), plan.mark.as_ref()) {
        let col_q = quote_ident(col);
        return match &plan.upper_bound {
            Some(upper) => run(
                &format!("{base_query} where {col_q} >= ? and {col_q} <= ?"),
                vec![mark.clone(), upper.clone()],
            ),
            None => run(&format!("{base_query} where {col_q} >= ?"), vec![mark.clone()]),
        };
    }
    if let (Some(upper), Some(col)) = (&plan.upper_bound, plan.col.as_ref()) {
        return run(&format!("{base_query} where {} <= ?", quote_ident(col)), vec![upper.clone()]);
    }
    run(base_query, Vec::new())
}

pub fn archive_db(
    source: &DbSource,
    root: &Path,
    index: &Connection,
    full_every: f64,
    emit_sync: bool,
    redact_ingest: bool,
) -> Result<Value> {
    let started = now_secs();
    let mut stats = Map::new();
    stats.insert("versions".into(), json!(0));
    stats.insert("skipped_tables".into(), json!([]));
    if !source.path.exists() {
        return Ok(Value::Object(stats));
    }
    let stamp = db_stamp(&source.path);
    let (was_stamp, full_at): (Option<String>, f64) = index
        .query_row("select stamp, full_at from db_state where name=?", [&source.name], |row| {
            Ok((row.get::<_, Option<String>>(0)?, row.get::<_, Option<f64>>(1)?.unwrap_or(0.0)))
        })
        .optional()?
        .unwrap_or((None, 0.0));
    let full_due = started - full_at >= full_every;
    if was_stamp.as_deref() == Some(stamp.as_str()) && !full_due {
        stats.insert("unchanged".into(), json!(true));
        return Ok(Value::Object(stats));
    }
    fs::create_dir_all(root.join("db"))?;
    let arc = db::open_rw(&root.join("db").join(format!("{}.sqlite", source.name)))?;
    ensure_archive_db_schema(&arc)?;
    let was_empty = arc.query_row("select 1 from versions limit 1", [], |_| Ok(())).optional()?.is_none();
    if was_empty && emit_sync {
        index.execute(
            "insert or ignore into db_sync_coverage(db, genesis, dirty, dirty_reason, updated_at) values(?,1,0,'',?)",
            params![source.name, started],
        )?;
    }
    let src = db::open_ro(&fs::canonicalize(&source.path)?)?;
    let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string();
    let mut committed: Vec<SyncRecord> = Vec::new();
    let mut added_new_keys = 0i64;
    let mut versions_added = 0i64;
    let mut skipped_tables: Vec<Value> = Vec::new();
    let prior: Option<(i64, i64)> = index
        .query_row("select row_count, version_count from db_stats where name=?", [&source.name], |row| {
            Ok((row.get::<_, Option<i64>>(0)?.unwrap_or(0), row.get::<_, Option<i64>>(1)?.unwrap_or(0)))
        })
        .optional()?;
    index.execute("delete from db_stats where name=?", [&source.name])?;
    let body = (|| -> Result<()> {
        let tables: Vec<String> = {
            let mut stmt = src.prepare(
                "select name from sqlite_master where type='table' and name not like 'sqlite_%' and sql not like 'CREATE VIRTUAL%'",
            )?;
            let names = stmt.query_map([], |row| row.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
            names
        };
        let (touched, snapshot_max) = detect_touched_threads(&src, source, &tables, index, full_due)?;
        if let Some(threads) = &touched {
            stats.insert("mode".into(), json!("event"));
            stats.insert("touched_threads".into(), json!(threads.len()));
        }
        let mut deferred_event_mark: Option<(String, Option<SqlValue>)> = None;
        for table in &tables {
            if !wanted(source, table) {
                skipped_tables.push(json!(table));
                continue;
            }
            let col = mark_column(&src, table, source)?;
            let mark_row = get_mark(index, &source.name, table)?;
            let seeded = mark_row.is_some();
            let mark = mark_row.filter(|m| *m != SqlValue::Null);
            let is_event_tbl = source.event_table.as_deref() == Some(table.as_str());
            let use_thread_filter = touched.is_some()
                && seeded
                && !is_event_tbl
                && is_event_driven_table(source, table)
                && has_leading_index(&src, table, "thread_id")?
                && !match &col {
                    Some(c) => has_leading_index(&src, table, c)?,
                    None => false,
                };
            let full = !use_thread_filter && (col.is_none() || mark.is_none() || full_due);
            let upper_bound = if is_event_tbl { snapshot_max.clone() } else { None };
            let new_mark = if is_event_tbl && snapshot_max.is_some() {
                snapshot_max.clone()
            } else if let (Some(c), false) = (&col, use_thread_filter) {
                let value: SqlValue = src.query_row(
                    &format!("select max({}) from {}", quote_ident(c), quote_ident(table)),
                    [],
                    |row| row.get(0),
                )?;
                Some(value).filter(|v| *v != SqlValue::Null)
            } else if col.is_some() && use_thread_filter && touched.as_ref().is_some_and(|t| !t.is_empty()) {
                mark.clone()
            } else {
                None
            };
            let plan = TablePlan { col, mark: mark.clone(), use_thread_filter, full, upper_bound, new_mark };
            let omitted: Vec<String> = source
                .omit_columns
                .iter()
                .find(|(tbl, _)| tbl == table)
                .map(|(_, cols)| cols.clone())
                .unwrap_or_default();
            let base_query = row_query(&src, table, &omitted)?;
            let mut known_pairs: Option<HashSet<(String, String)>> = None;
            let mut known_keys: Option<HashSet<String>> = None;
            if plan.full {
                let mut stmt = arc.prepare("select key, sha from versions where tbl=?")?;
                let pairs = stmt
                    .query_map([table], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
                    .collect::<rusqlite::Result<HashSet<_>>>()?;
                known_keys = Some(pairs.iter().map(|(k, _)| k.clone()).collect());
                known_pairs = Some(pairs);
            }
            let mut table_records: Vec<SyncRecord> = Vec::new();
            arc.execute_batch("begin")?;
            let insert_result = (|| -> Result<()> {
                let mut insert = arc.prepare_cached("insert into versions values(?,?,?,?,?)")?;
                let mut exists_pair = arc.prepare_cached("select 1 from versions where tbl=? and key=? and sha=?")?;
                let mut exists_key = arc.prepare_cached("select 1 from versions where tbl=? and key=? limit 1")?;
                collect_rows(&src, &base_query, &plan, touched.as_ref(), &mut |key, raw_row| {
                    let row_json = if redact_ingest { redact_json_row(&raw_row) } else { raw_row };
                    let sha = hex::encode(Sha1::digest(row_json.as_bytes()));
                    if let Some(pairs) = known_pairs.as_mut() {
                        if !pairs.insert((key.clone(), sha.clone())) {
                            return Ok(());
                        }
                        if let Some(keys) = known_keys.as_mut() {
                            if keys.insert(key.clone()) {
                                added_new_keys += 1;
                            }
                        }
                    } else {
                        if exists_pair.exists(params![table, key, sha])? {
                            return Ok(());
                        }
                        if !exists_key.exists(params![table, key])? {
                            added_new_keys += 1;
                        }
                    }
                    insert.execute(params![table, key, sha, now, zlib_compress(row_json.as_bytes())?])?;
                    versions_added += 1;
                    if emit_sync {
                        table_records.push(SyncRecord {
                            table: table.clone(),
                            key,
                            sha,
                            seen_at: now.clone(),
                            row_json,
                        });
                    }
                    Ok(())
                })
            })();
            if let Err(err) = insert_result {
                let _ = arc.execute_batch("rollback");
                return Err(err);
            }
            if emit_sync && !table_records.is_empty() {
                mark_coverage_dirty(index, &source.name, "sync segment pending write")?;
            }
            arc.execute_batch("commit")?;
            committed.extend(table_records);
            let stored_mark = plan.new_mark.clone().or(plan.mark.clone());
            if is_event_tbl {
                deferred_event_mark = Some((table.clone(), stored_mark));
            } else {
                index.execute(
                    "insert or replace into marks values(?,?,?)",
                    params![source.name, table, stored_mark.unwrap_or(SqlValue::Null)],
                )?;
            }
        }
        if let Some((table, mark)) = deferred_event_mark {
            index.execute(
                "insert or replace into marks values(?,?,?)",
                params![source.name, table, mark.unwrap_or(SqlValue::Null)],
            )?;
        }
        update_db_stats_cache(index, &arc, &source.name, prior, versions_added, added_new_keys)?;
        Ok(())
    })();
    stats.insert("versions".into(), json!(versions_added));
    stats.insert("skipped_tables".into(), Value::Array(skipped_tables));
    if emit_sync && !committed.is_empty() {
        match write_db_sync_segment(root, &source.name, &committed) {
            Ok(Some(segment)) => {
                stats.insert("sync_segment".into(), json!(segment));
                index.execute(
                    "update db_sync_coverage set dirty=0, dirty_reason='', updated_at=?
                     where db=? and dirty_reason='sync segment pending write'",
                    params![now_secs(), source.name],
                )?;
            }
            Ok(None) => {}
            Err(err) => {
                let message = format!("OSError: {err}");
                stats.insert("sync_error".into(), json!(message));
                mark_coverage_dirty(index, &source.name, &message)?;
                eprintln!("sync segment {}: {message}", source.name);
            }
        }
    }
    body?;
    index.execute(
        "insert or replace into db_state values(?,?,?)",
        params![source.name, stamp, if full_due { started } else { full_at }],
    )?;
    Ok(Value::Object(stats))
}

pub struct RunOptions {
    pub file_sources: Vec<FileSource>,
    pub db_sources: Vec<DbSource>,
    pub update_catalog: bool,
    pub redact_ingest: bool,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            file_sources: config::file_sources(),
            db_sources: config::db_sources(),
            update_catalog: true,
            redact_ingest: config::redact_ingest(),
        }
    }
}

pub enum RunError {
    Busy,
    Unmounted(PathBuf),
    Failed(anyhow::Error),
}

impl From<anyhow::Error> for RunError {
    fn from(err: anyhow::Error) -> Self {
        RunError::Failed(err)
    }
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunError::Busy => write!(f, "another run is in progress"),
            RunError::Unmounted(root) => write!(f, "{} is on an unmounted volume. Nothing archived.", root.display()),
            RunError::Failed(err) => write!(f, "{err}"),
        }
    }
}

fn source_changed(stats: &Map<String, Value>, name: &str) -> bool {
    stats.get(name).and_then(Value::as_object).is_some_and(|s| {
        ["new", "grown", "replaced"].iter().any(|key| s.get(*key).and_then(Value::as_i64).unwrap_or(0) > 0)
    })
}

pub fn run(root: &Path, options: &RunOptions) -> std::result::Result<Value, RunError> {
    if !storage::on_its_volume(root) {
        return Err(RunError::Unmounted(root.to_path_buf()));
    }
    create_private_dir(root)?;
    let Some(_lock) = lock::try_lock(&root.join(".lock"))? else { return Err(RunError::Busy) };
    let started = now_secs();
    let index = open_index(root)?;
    let mut stats = Map::new();
    for source in &options.file_sources {
        stats.insert(source.name.clone(), archive_files(source, root, &index, options.redact_ingest)?);
    }
    let marker = root.join("packed-at");
    let stale = fs::metadata(&marker).map(|m| now_secs() - storage::mtime_secs(&m) > PACK_EVERY).unwrap_or(true);
    if stale {
        stats.insert("pack".into(), storage::pack_default(root).to_json());
        touch(&marker)?;
    }
    for source in &options.db_sources {
        let result = archive_db(source, root, &index, FULL_SCAN_EVERY, true, options.redact_ingest)
            .unwrap_or_else(|err| json!({"error": err.to_string()}));
        stats.insert(source.name.clone(), result);
    }
    let mut primary = root.join("db").join("t3code.sqlite");
    if !primary.exists() {
        primary = root.join("db").join("t3.sqlite");
    }
    let fornax_changed = source_changed(&stats, FORNAX_SOURCE);
    if options.update_catalog && (primary.exists() || fornax_changed) {
        let db_key = primary.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        let changed = stats.get(&db_key).and_then(|s| s.get("versions")).and_then(Value::as_i64).unwrap_or(0) > 0;
        if changed || fornax_changed || !root.join("catalog.sqlite").exists() {
            let result = crate::catalog::sync_catalog(root, false, true)
                .unwrap_or_else(|err| json!({"error": format!("RuntimeError: {err}")}));
            stats.insert("catalog".into(), result);
        }
    }
    let remote = config::env_str("TABULARIUM_REMOTE");
    let thin_mode = config::env_flag("TABULARIUM_THIN_MODE", false);
    let catalog_stats = stats.get("catalog").cloned().unwrap_or(Value::Null);
    let chunks_changed = catalog_stats.get("exported_chunks").and_then(Value::as_i64).unwrap_or(0) > 0
        || catalog_stats.get("exported_deletes").and_then(Value::as_i64).unwrap_or(0) > 0;
    let db_changed = options
        .db_sources
        .iter()
        .any(|src| stats.get(&src.name).and_then(|s| s.get("sync_segment")).is_some());
    if !remote.is_empty() && (chunks_changed || (thin_mode && db_changed)) {
        let outcome = if thin_mode {
            crate::cloud::offload_to_remote(root, &remote, true, true, false, false, 1800, false).and_then(|offload| {
                stats.insert("remote_offload".into(), offload);
                let vacuum = stats.contains_key("pack");
                crate::cloud::thin_prune_local_data(root, vacuum, false).map(|pruned| {
                    stats.insert("thin_prune".into(), pruned);
                })
            })
        } else {
            crate::cloud::sync_to_remote(root, &remote, false, false, 600).map(|synced| {
                stats.insert("remote_sync".into(), synced);
            })
        };
        if let Err(err) = outcome {
            let key = if thin_mode { "thin_mode_error" } else { "remote_sync" };
            stats.insert(key.into(), json!({"warning": err.to_string()}));
        }
    }
    let seconds = pyjson::round_to(now_secs() - started, 1);
    let stats_value = Value::Object(stats.clone());
    index
        .execute(
            "insert into runs values(?,?,?)",
            params![started, seconds, pyjson::dumps(&stats_value, Style::Spaced, true)],
        )
        .map_err(|err| RunError::Failed(anyhow!(err)))?;
    let mut out = Map::new();
    out.insert("seconds".into(), pyjson::float_value(seconds));
    out.extend(stats);
    Ok(Value::Object(out))
}

pub fn create_private_dir(path: &Path) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    if !path.is_dir() {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(path)?;
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

pub fn touch(path: &Path) -> Result<()> {
    let file = fs::OpenOptions::new().create(true).append(true).open(path)?;
    file.set_modified(std::time::SystemTime::now())?;
    Ok(())
}

pub fn ensure_dir_exists(path: &Path) -> Result<()> {
    if !path.exists() {
        bail!("{} does not exist", path.display());
    }
    Ok(())
}
