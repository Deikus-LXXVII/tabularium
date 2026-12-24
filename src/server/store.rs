use crate::db::{self, opt_text, ref_to_json, to_sql};
use crate::stored_verdict::{self, StoredVerdict};
use crate::pyjson::{self, py_str, truthy};
use crate::server::intelligence;
use anyhow::{anyhow, Result};
use regex::Regex;
use rusqlite::functions::FunctionFlags;
use rusqlite::types::Value as SqlValue;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::ops::Deref;
use std::sync::{LazyLock, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Duration;
use usearch::{Index, IndexOptions, MetricKind, ScalarKind};

pub const MESSAGE_KINDS: [&str; 4] = ["assistant_message", "user_message", "handoff", "compaction"];

const FTS_STOP_WORDS: [&str; 89] = [
    "a", "an", "and", "are", "as", "at", "be", "by", "for", "from", "how", "in", "is", "it", "of", "on", "or", "that",
    "the", "this", "to", "was", "what", "when", "where", "which", "who", "why", "with", "без", "бы", "был", "была",
    "были", "было", "в", "во", "все", "где", "да", "для", "до", "его", "ее", "если", "есть", "же", "за", "и", "из",
    "или", "их", "к", "как", "ко", "когда", "ли", "мы", "на", "не", "но", "о", "об", "он", "она", "они", "от", "по",
    "под", "почему", "при", "про", "с", "со", "так", "там", "теперь", "то", "только", "тут", "у", "уже", "через",
    "что", "чтобы", "эта", "эти", "это", "этот",
];

static FTS_TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\w./:-]+").expect("fts token pattern"));

fn kind_weight(kind: &str) -> f64 {
    match kind {
        "assistant_message" => 1.35,
        "handoff" => 1.30,
        "compaction" | "error" => 1.25,
        "user_message" => 1.20,
        "file_change" | "subagent" => 0.95,
        "command_execution" | "web_search" => 0.85,
        "dynamic_tool" => 0.70,
        "file_search" => 0.65,
        "todo_list" => 0.60,
        "delegation_outcome" => 0.05,
        _ => 1.0,
    }
}

const NOISY_TOOL_NAMES: [&str; 3] = ["ToolSearch", "update_steps", "manage_task"];

pub fn extract_fts_tokens(query: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut tokens = Vec::new();
    for raw in FTS_TOKEN_RE.find_iter(query) {
        let cleaned = raw.as_str().trim_matches(|c| ".:/-_".contains(c));
        if cleaned.chars().count() < 2 {
            continue;
        }
        let lower = cleaned.to_lowercase();
        if FTS_STOP_WORDS.contains(&lower.as_str()) || !seen.insert(lower) {
            continue;
        }
        tokens.push(cleaned.to_string());
    }
    tokens
}

pub fn is_specific_token(token: &str) -> bool {
    if token.chars().any(|c| "-_/.:".contains(c)) || token.chars().any(char::is_numeric) {
        return true;
    }
    if token.chars().skip(1).any(char::is_uppercase) {
        return true;
    }
    token.is_ascii() && token.chars().count() >= 4
}

pub fn quote_fts_token(token: &str) -> String {
    format!("\"{}\"", token.replace('"', "\"\""))
}

pub fn build_fts_queries(query: &str) -> Vec<String> {
    let tokens = extract_fts_tokens(query);
    if tokens.is_empty() {
        let stripped = crate::text::py_strip(query);
        return if stripped.is_empty() { Vec::new() } else { vec![quote_fts_token(stripped)] };
    }
    let mut queries = Vec::new();
    let specific: Vec<&String> = tokens.iter().filter(|t| is_specific_token(t)).collect();
    if tokens.len() <= 4 {
        queries.push(tokens.iter().map(|t| quote_fts_token(t)).collect::<Vec<_>>().join(" AND "));
    } else if (2..=5).contains(&specific.len()) {
        queries.push(specific.iter().map(|t| quote_fts_token(t)).collect::<Vec<_>>().join(" AND "));
    }
    let mut broad_tokens: Vec<&String> = specific.iter().take(6).copied().collect();
    broad_tokens.extend(tokens.iter().filter(|t| !specific.contains(t)).take(6));
    let broad = broad_tokens.iter().take(12).map(|t| quote_fts_token(t)).collect::<Vec<_>>().join(" OR ");
    if !queries.contains(&broad) {
        queries.push(broad);
    }
    queries
}

pub fn chunk_rank_multiplier(chunk: &Map<String, Value>, explicit_kind: bool) -> f64 {
    if explicit_kind {
        return 1.0;
    }
    let text_of = |key: &str| chunk.get(key).filter(|v| truthy(v)).map(py_str).unwrap_or_default();
    let mut mult = kind_weight(&text_of("kind"));
    let tool = text_of("tool_name");
    let text = text_of("text");
    let noisy_delegate =
        tool == "t3-code.delegate_task" && text.contains("\"childThreadId\"") && text.contains("\"status\":\"starting\"");
    if NOISY_TOOL_NAMES.contains(&tool.as_str()) || noisy_delegate {
        mult *= 0.45;
    } else if text.starts_with("[command_execution] (completed): Workspace ready") {
        mult *= 0.35;
    }
    mult
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Filters {
    pub messages_only: bool,
    pub project: String,
    pub project_titles: Option<Vec<String>>,
    pub model: String,
    pub provider: String,
    pub kind: String,
    pub tool_name: String,
    pub thread_id: String,
    pub since: String,
    pub until: String,
}

impl Filters {
    pub fn from_body(body: &Map<String, Value>) -> Self {
        let text = |key: &str| match body.get(key) {
            None | Some(Value::Null) => String::new(),
            Some(value) => py_str(value),
        };
        let messages_only = match body.get("messages_only") {
            Some(Value::Bool(true)) => true,
            Some(Value::String(s)) => matches!(s.to_lowercase().as_str(), "1" | "true" | "yes"),
            _ => false,
        };
        Self {
            messages_only,
            project: text("project"),
            project_titles: None,
            model: text("model"),
            provider: text("provider"),
            kind: text("kind"),
            tool_name: text("tool_name"),
            thread_id: text("thread_id"),
            since: text("since"),
            until: text("until"),
        }
    }

    pub fn any(&self) -> bool {
        self.messages_only
            || self.project_titles.is_some()
            || [&self.project, &self.model, &self.provider, &self.kind, &self.tool_name, &self.thread_id, &self.since, &self.until]
                .iter()
                .any(|v| !v.is_empty())
    }

    fn matches(&self, row: &Map<String, Value>) -> bool {
        let field = |key: &str| row.get(key).filter(|v| !v.is_null()).map(py_str).unwrap_or_default();
        if self.messages_only && !MESSAGE_KINDS.contains(&field("kind").as_str()) {
            return false;
        }
        let contains = |needle: &str, key: &str| needle.is_empty() || field(key).to_lowercase().contains(&needle.to_lowercase());
        if let Some(titles) = &self.project_titles {
            if !titles.contains(&field("project_title")) {
                return false;
            }
        }
        if !contains(&self.project, "project_title")
            || !contains(&self.model, "model")
            || !contains(&self.provider, "provider")
            || !contains(&self.tool_name, "tool_name")
        {
            return false;
        }
        if !self.kind.is_empty() && field("kind") != self.kind {
            return false;
        }
        if !self.thread_id.is_empty() && !field("thread_id").starts_with(&self.thread_id) {
            return false;
        }
        let created = field("created_at");
        if !self.since.is_empty() && created < self.since {
            return false;
        }
        if !self.until.is_empty() && created > self.until {
            return false;
        }
        true
    }

    fn sql_clauses(&self, alias: &str) -> (Vec<String>, Vec<SqlValue>) {
        let mut clauses = Vec::new();
        let mut args = Vec::new();
        if self.messages_only {
            clauses.push(format!("{alias}.kind in ({})", vec!["?"; MESSAGE_KINDS.len()].join(",")));
            args.extend(MESSAGE_KINDS.iter().map(|k| SqlValue::Text(k.to_string())));
        }
        if !self.kind.is_empty() {
            clauses.push(format!("{alias}.kind = ?"));
            args.push(SqlValue::Text(self.kind.clone()));
        }
        if let Some(titles) = &self.project_titles {
            if titles.is_empty() {
                clauses.push("1 = 0".to_string());
            } else {
                clauses.push(format!("{alias}.project_title in ({})", vec!["?"; titles.len()].join(",")));
                args.extend(titles.iter().cloned().map(SqlValue::Text));
            }
        }
        for (value, column) in [(&self.project, "project_title"), (&self.model, "model"), (&self.provider, "provider"), (&self.tool_name, "tool_name")] {
            if !value.is_empty() {
                clauses.push(format!("instr(py_lower({alias}.{column}), ?) > 0"));
                args.push(SqlValue::Text(value.to_lowercase()));
            }
        }
        if !self.thread_id.is_empty() {
            clauses.push(format!("{alias}.thread_id like ? escape '\\'"));
            args.push(SqlValue::Text(format!("{}%", escape_like(&self.thread_id))));
        }
        if !self.since.is_empty() {
            clauses.push(format!("coalesce({alias}.created_at, '') >= ?"));
            args.push(SqlValue::Text(self.since.clone()));
        }
        if !self.until.is_empty() {
            clauses.push(format!("coalesce({alias}.created_at, '') <= ?"));
            args.push(SqlValue::Text(self.until.clone()));
        }
        (clauses, args)
    }
}

pub fn resolve_project_titles(con: &Connection, project: &str) -> Result<Vec<String>> {
    let mut stmt = con.prepare("select distinct project_title from chunks where project_title is not null and project_title != '' and kind != 'delegation_outcome'")?;
    let titles = stmt.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    let wanted = project.to_lowercase();
    let mut exact: Vec<String> = titles.iter().filter(|title| title.to_lowercase() == wanted).cloned().collect();
    if !exact.is_empty() {
        exact.sort();
        return Ok(exact);
    }
    let mut partial: Vec<String> = titles.into_iter().filter(|title| title.to_lowercase().contains(&wanted)).collect();
    partial.sort();
    Ok(partial)
}

pub fn escape_like(value: &str) -> String {
    value.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
}

pub fn register_functions(con: &Connection) -> Result<()> {
    con.create_scalar_function("py_lower", 1, FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC, |ctx| {
        Ok(opt_text(ctx.get_raw(0)).unwrap_or_default().to_lowercase())
    })?;
    Ok(())
}

const READER_POOL_LIMIT: usize = 32;
const READER_MMAP_BYTES: i64 = 1 << 30;
const WAL_SIZE_LIMIT_BYTES: i64 = 64 << 20;
const WAL_TRUNCATE_BUSY_WAIT: Duration = Duration::from_secs(2);

pub struct MemoryStore {
    pub db_path: PathBuf,
    pub index_path: PathBuf,
    pub vector_dim: usize,
    concurrent_searches: usize,
    writer: Mutex<Connection>,
    idle_readers: Mutex<Vec<Connection>>,
    index: RwLock<Index>,
}

pub struct ReadSnapshot<'store> {
    store: &'store MemoryStore,
    con: Option<Connection>,
}

impl Deref for ReadSnapshot<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        self.con.as_ref().expect("snapshot connection is present until drop")
    }
}

impl Drop for ReadSnapshot<'_> {
    fn drop(&mut self) {
        let Some(con) = self.con.take() else { return };
        if con.execute_batch("rollback").is_err() {
            return;
        }
        let mut idle = self.store.idle_readers.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if idle.len() < READER_POOL_LIMIT {
            idle.push(con);
        }
    }
}

enum VectorChange<'batch> {
    Remove(i64),
    Put(i64, &'batch [f32]),
}

fn new_index(dim: usize, concurrent_searches: usize) -> Result<Index> {
    let options = IndexOptions {
        dimensions: dim,
        metric: MetricKind::Cos,
        quantization: ScalarKind::F16,
        connectivity: 0,
        expansion_add: 0,
        expansion_search: 0,
        multi: false,
    };
    let index = Index::new(&options).map_err(|err| anyhow!("usearch: {err}"))?;
    reserve_vectors(&index, 0, concurrent_searches)?;
    Ok(index)
}

fn reserve_vectors(index: &Index, capacity: usize, concurrent_searches: usize) -> Result<()> {
    index.reserve_capacity_and_threads(capacity, concurrent_searches).map_err(|err| anyhow!("usearch reserve: {err}"))
}

fn ensure_capacity(index: &Index, extra: usize, concurrent_searches: usize) -> Result<()> {
    if index.size() + extra > index.capacity() {
        let target = (index.capacity() * 2).max(index.size() + extra).max(1024);
        reserve_vectors(index, target, concurrent_searches)?;
    }
    Ok(())
}

fn add_vector(index: &Index, seq: i64, vector: &[f32], concurrent_searches: usize) -> Result<()> {
    ensure_capacity(index, 1, concurrent_searches)?;
    index.add(seq as u64, vector).map_err(|err| anyhow!("usearch add: {err}"))
}

fn remove_vector(index: &Index, seq: i64) {
    if index.contains(seq as u64) {
        let _ = index.remove(seq as u64);
    }
}

pub const CHUNK_FETCH_COLUMNS: [&str; 21] = [
    "seq", "chunk_id", "generation", "kind", "thread_id", "parent_thread_id", "project_id", "project_title", "workspace_root",
    "run_id", "item_id", "provider", "model", "tool_name", "status", "file_paths", "created_at", "updated_at",
    "token_estimate", "raw_ref", "text",
];

const THREAD_COLUMNS: [&str; 14] = [
    "seq", "chunk_id", "kind", "thread_id", "project_title", "run_id", "provider", "model", "tool_name", "status",
    "file_paths", "created_at", "raw_ref", "text",
];

fn row_to_map(row: &rusqlite::Row, columns: &[&str]) -> rusqlite::Result<Map<String, Value>> {
    let mut item = Map::new();
    for (idx, col) in columns.iter().enumerate() {
        item.insert(col.to_string(), ref_to_json(row.get_ref(idx)?));
    }
    if let Some(Value::String(paths)) = item.get("file_paths") {
        let parsed = if paths.is_empty() { json!([]) } else { pyjson::parse(paths).unwrap_or_else(|| json!([])) };
        item.insert("file_paths".into(), parsed);
    } else if item.contains_key("file_paths") {
        item.insert("file_paths".into(), json!([]));
    }
    Ok(item)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThreadWindow {
    Head,
    Tail,
    Around(i64),
}

pub struct ScoredHit {
    pub score: f64,
    pub vector_score: Option<f64>,
    pub item: Map<String, Value>,
}

impl MemoryStore {
    pub fn open(db_path: &Path, index_path: &Path, vector_dim: usize, concurrent_searches: usize) -> Result<Self> {
        if let Some(parent) = db_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            crate::storage::create_private_dir(parent)?;
        }
        let con = db::open_rw(db_path)?;
        register_functions(&con)?;
        con.pragma_update(None, "journal_mode", "WAL")?;
        con.pragma_update(None, "synchronous", "NORMAL")?;
        con.pragma_update(None, "journal_size_limit", WAL_SIZE_LIMIT_BYTES)?;
        db::secure_sqlite_files(db_path);
        con.execute_batch(
            "create table if not exists meta(key text primary key, value text);
            create table if not exists chunks(
                seq integer primary key, chunk_id text unique not null, content_sha256 text not null,
                generation text not null, kind text not null, thread_id text, parent_thread_id text,
                project_id text, project_title text, workspace_root text, run_id text, item_id text,
                provider text, model text, tool_name text, status text, file_paths text, created_at text,
                updated_at text, token_estimate int, raw_ref text, text text not null
            );
            create index if not exists idx_mem_chunks_thread on chunks(thread_id, created_at);
            create index if not exists idx_mem_chunks_project on chunks(project_title);
            create index if not exists idx_mem_chunks_kind on chunks(kind);
            create index if not exists idx_mem_chunks_model on chunks(model);
            create index if not exists idx_mem_chunks_created on chunks(created_at);
            create table if not exists tombstones(chunk_id text primary key, deleted_seq int not null, deleted_at text not null);
            create table if not exists ingested_files(
                relpath text primary key, generation text not null, lines_done int not null default 0,
                completed int not null default 0, updated_at text not null
            );
            create virtual table if not exists memory_fts using fts5(
                chunk_id unindexed, kind unindexed, thread_id unindexed, project_title, tool_name, file_paths, text,
                tokenize='unicode61'
            );",
        )?;
        stored_verdict::ensure_verdict_columns(&con, "chunks")?;
        intelligence::ensure_intelligence_schema(&con)?;
        let index = new_index(vector_dim, concurrent_searches)?;
        if index_path.exists() {
            index.load(&index_path.to_string_lossy()).map_err(|err| anyhow!("usearch load {}: {err}", index_path.display()))?;
            reserve_vectors(&index, index.capacity(), concurrent_searches)?;
        }
        Ok(Self {
            db_path: db_path.to_path_buf(),
            index_path: index_path.to_path_buf(),
            vector_dim,
            concurrent_searches,
            writer: Mutex::new(con),
            idle_readers: Mutex::new(Vec::new()),
            index: RwLock::new(index),
        })
    }

    pub fn writer(&self) -> MutexGuard<'_, Connection> {
        self.writer.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn reader(&self) -> Result<ReadSnapshot<'_>> {
        let idle = self.idle_readers.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).pop();
        let con = match idle {
            Some(con) => con,
            None => {
                let con = db::open_ro(&self.db_path)?;
                con.pragma_update(None, "mmap_size", READER_MMAP_BYTES)?;
                register_functions(&con)?;
                con
            }
        };
        con.execute_batch("begin")?;
        con.query_row("select count(*) from sqlite_master", [], |_| Ok(()))?;
        Ok(ReadSnapshot { store: self, con: Some(con) })
    }

    fn vectors(&self) -> RwLockReadGuard<'_, Index> {
        self.index.read().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn vectors_mut(&self) -> RwLockWriteGuard<'_, Index> {
        self.index.write().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn has_vector(&self, seq: i64) -> bool {
        self.vectors().contains(seq as u64)
    }

    pub fn matching_projects(&self, project: &str) -> Result<Vec<String>> {
        resolve_project_titles(&*self.reader()?, project)
    }

    pub fn get_meta(&self, key: &str) -> Result<Option<String>> {
        db::get_meta(&*self.reader()?, key)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        db::set_meta(&self.writer(), key, value)
    }

    pub fn ensure_generation(&self, generation: &str) -> Result<bool> {
        let con = self.writer();
        let current = db::get_meta(&con, "active_generation")?;
        let replaces_generation = match current.as_deref() {
            Some(active) if active == generation => return Ok(true),
            Some(active) if active > generation => return Ok(false),
            Some(_) => true,
            None => false,
        };
        let transaction = con.unchecked_transaction()?;
        if replaces_generation {
            intelligence::ensure_intelligence_schema(&con)?;
            con.execute_batch(
                "delete from chunks; delete from tombstones; delete from ingested_files; delete from memory_fts;
                 delete from thread_summaries; delete from distilled_fts; delete from error_fixes;
                 delete from error_fixes_fts; delete from error_events;",
            )?;
            intelligence::forget_intelligence_progress(&con)?;
        }
        con.execute("insert or replace into meta values('active_generation', ?)", [generation])?;
        if !replaces_generation {
            transaction.commit()?;
            return Ok(true);
        }
        let empty_index = new_index(self.vector_dim, self.concurrent_searches)?;
        save_index(&empty_index, &self.index_path)?;
        transaction.commit()?;
        *self.vectors_mut() = empty_index;
        Ok(true)
    }

    pub fn truncate_wal(&self) -> Result<()> {
        let con = self.writer();
        con.busy_timeout(WAL_TRUNCATE_BUSY_WAIT)?;
        let checkpoint = con.query_row("pragma wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
        con.busy_timeout(db::BUSY_TIMEOUT)?;
        Ok(checkpoint?)
    }

    pub fn get_file_progress(&self, relpath: &str) -> Result<(usize, bool)> {
        let row: Option<(i64, i64)> = self
            .writer()
            .query_row("select lines_done, completed from ingested_files where relpath=?", [relpath], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        Ok(row.map(|(done, completed)| (done as usize, completed != 0)).unwrap_or((0, false)))
    }

    pub fn set_file_progress(&self, relpath: &str, generation: &str, lines_done: usize, completed: bool) -> Result<()> {
        let now = crate::storage::utc_iso_seconds();
        self.writer().execute(
            "insert or replace into ingested_files values(?,?,?,?,?)",
            params![relpath, generation, lines_done as i64, i64::from(completed), now],
        )?;
        Ok(())
    }

    pub fn upsert_batch(&self, records: &[Map<String, Value>], vectors: &[Vec<f32>]) -> Result<usize> {
        if records.is_empty() {
            return Ok(0);
        }
        let con = self.writer();
        let mut applied = 0;
        let mut vector_changes = Vec::with_capacity(records.len());
        con.execute_batch("begin")?;
        let outcome = (|| -> Result<()> {
            for (rec, vec) in records.iter().zip(vectors) {
                let seq = rec.get("seq").and_then(Value::as_i64).ok_or_else(|| anyhow!("record without seq"))?;
                let chunk_id = rec.get("chunk_id").map(py_str).unwrap_or_default();
                let tomb: Option<i64> =
                    con.query_row("select deleted_seq from tombstones where chunk_id=?", [&chunk_id], |r| r.get(0)).optional()?;
                if tomb.is_some_and(|deleted| deleted >= seq) {
                    continue;
                }
                let existing: Option<i64> =
                    con.query_row("select seq from chunks where chunk_id=?", [&chunk_id], |r| r.get(0)).optional()?;
                if let Some(old_seq) = existing {
                    if old_seq > seq {
                        continue;
                    }
                    if old_seq == seq {
                        if !self.has_vector(seq) {
                            vector_changes.push(VectorChange::Put(seq, vec));
                            applied += 1;
                        }
                        continue;
                    }
                    con.execute("delete from chunks where seq=?", [old_seq])?;
                    intelligence::forget_replaced_chunk(&con, old_seq)?;
                    con.execute("delete from memory_fts where rowid=?", [old_seq])?;
                    vector_changes.push(VectorChange::Remove(old_seq));
                }
                let get = |key: &str| rec.get(key).cloned().unwrap_or(Value::Null);
                let text_or = |key: &str, default: &str| {
                    let value = get(key);
                    if truthy(&value) { py_str(&value) } else { default.to_string() }
                };
                let file_paths: Vec<String> =
                    get("file_paths").as_array().map(|a| a.iter().map(py_str).collect()).unwrap_or_default();
                let file_paths_json = pyjson::spaced(&json!(file_paths));
                let kind = text_or("kind", "unknown");
                let text = text_or("text", "");
                let verdict = StoredVerdict::from_json(rec);
                con.execute(
                    "insert or replace into chunks(seq, chunk_id, content_sha256, generation, kind, thread_id, parent_thread_id,
                        project_id, project_title, workspace_root, run_id, item_id, provider, model, tool_name, status,
                        file_paths, created_at, updated_at, token_estimate, raw_ref, text,
                        oracle_rules, check_verdict, check_normalized, check_working_dirs, follow_up_inert, exit_code)
                     values(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
                    params![
                        seq,
                        chunk_id,
                        text_or("content_sha256", ""),
                        text_or("generation", ""),
                        kind,
                        to_sql(&get("thread_id")),
                        to_sql(&get("parent_thread_id")),
                        to_sql(&get("project_id")),
                        to_sql(&get("project_title")),
                        to_sql(&get("workspace_root")),
                        to_sql(&get("run_id")),
                        to_sql(&get("item_id")),
                        to_sql(&get("provider")),
                        to_sql(&get("model")),
                        to_sql(&get("tool_name")),
                        to_sql(&get("status")),
                        file_paths_json,
                        to_sql(&get("created_at")),
                        to_sql(&get("updated_at")),
                        to_sql(&get("token_estimate")),
                        to_sql(&get("raw_ref")),
                        text,
                        verdict.oracle_rules,
                        verdict.check_verdict,
                        verdict.check_normalized,
                        verdict.check_working_dirs,
                        verdict.follow_up_inert,
                        verdict.exit_code,
                    ],
                )?;
                con.execute("delete from memory_fts where rowid=?", [seq])?;
                con.execute(
                    "insert into memory_fts(rowid, chunk_id, kind, thread_id, project_title, tool_name, file_paths, text)
                     values(?,?,?,?,?,?,?,?)",
                    params![
                        seq,
                        chunk_id,
                        kind,
                        text_or("thread_id", ""),
                        text_or("project_title", ""),
                        text_or("tool_name", ""),
                        file_paths.join(" "),
                        text,
                    ],
                )?;
                vector_changes.push(VectorChange::Put(seq, vec));
                applied += 1;
            }
            Ok(())
        })();
        match outcome {
            Ok(()) => con.execute_batch("commit")?,
            Err(err) => {
                let _ = con.execute_batch("rollback");
                return Err(err);
            }
        }
        let index = self.vectors_mut();
        for change in vector_changes {
            match change {
                VectorChange::Remove(seq) => remove_vector(&index, seq),
                VectorChange::Put(seq, vector) => {
                    remove_vector(&index, seq);
                    add_vector(&index, seq, vector, self.concurrent_searches)?;
                }
            }
        }
        Ok(applied)
    }

    pub fn apply_tombstones(&self, records: &[Map<String, Value>]) -> Result<usize> {
        if records.is_empty() {
            return Ok(0);
        }
        let con = self.writer();
        let mut removed_seqs: Vec<i64> = Vec::new();
        let mut deleted_chunks = Vec::new();
        let transaction = con.unchecked_transaction()?;
        for rec in records {
            let chunk_id = rec.get("chunk_id").map(py_str).unwrap_or_default();
            let deleted_seq = rec.get("deleted_seq").and_then(Value::as_i64).unwrap_or(0);
            let deleted_at = rec.get("deleted_at").filter(|v| truthy(v)).map(py_str).unwrap_or_default();
            let prev: Option<i64> =
                con.query_row("select deleted_seq from tombstones where chunk_id=?", [&chunk_id], |r| r.get(0)).optional()?;
            if prev.is_none_or(|p| deleted_seq > p) {
                con.execute("insert or replace into tombstones values(?,?,?)", params![chunk_id, deleted_seq, deleted_at])?;
            }
            let existing: Option<(i64, Option<String>)> = con
                .query_row("select seq, thread_id from chunks where chunk_id=?", [&chunk_id], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?;
            if let Some((cur_seq, thread_id)) = existing {
                if deleted_seq == 0 || cur_seq <= deleted_seq {
                    deleted_chunks.push(intelligence::DeletedChunk { seq: cur_seq, thread_id: thread_id.unwrap_or_default() });
                    con.execute("delete from chunks where seq=?", [cur_seq])?;
                    con.execute("delete from memory_fts where rowid=?", [cur_seq])?;
                    removed_seqs.push(cur_seq);
                }
            }
        }
        intelligence::reconcile_deleted_chunks(&con, &deleted_chunks)?;
        transaction.commit()?;
        let index = self.vectors_mut();
        for seq in &removed_seqs {
            remove_vector(&index, *seq);
        }
        Ok(removed_seqs.len())
    }

    pub fn missing_vector_records(&self, limit: usize) -> Result<Vec<Map<String, Value>>> {
        let con = self.reader()?;
        let mut stmt = con.prepare("select seq from chunks order by seq")?;
        let seqs = stmt.query_map([], |r| r.get::<_, i64>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        let missing: Vec<i64> = {
            let index = self.vectors();
            seqs.into_iter().filter(|seq| !index.contains(*seq as u64)).take(limit).collect()
        };
        if missing.is_empty() {
            return Ok(Vec::new());
        }
        let cols = ["seq", "chunk_id", "project_title", "kind", "tool_name", "model", "text"];
        let sql = format!(
            "select {} from chunks where seq in ({}) order by seq",
            cols.join(", "),
            vec!["?"; missing.len()].join(",")
        );
        let mut stmt = con.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(missing.iter()), |r| row_to_map(r, &cols))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn add_vectors_only(&self, seqs: &[i64], vectors: &[Vec<f32>]) -> Result<usize> {
        let index = self.vectors_mut();
        let mut added = 0;
        for (seq, vec) in seqs.iter().zip(vectors) {
            if !index.contains(*seq as u64) {
                add_vector(&index, *seq, vec, self.concurrent_searches)?;
                added += 1;
            }
        }
        Ok(added)
    }

    pub fn save_vectors(&self) -> Result<()> {
        let _saves_wait_for_the_writer = self.writer();
        save_index(&self.vectors(), &self.index_path)
    }

    fn fetch_chunks(con: &Connection, seqs: &[i64]) -> Result<HashMap<i64, Map<String, Value>>> {
        let mut out = HashMap::new();
        for batch in seqs.chunks(900) {
            let sql = format!(
                "select {} from chunks where seq in ({})",
                CHUNK_FETCH_COLUMNS.join(", "),
                vec!["?"; batch.len()].join(",")
            );
            let mut stmt = con.prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(batch.iter()), |r| row_to_map(r, &CHUNK_FETCH_COLUMNS))?;
            for row in rows {
                let item = row?;
                if let Some(seq) = item.get("seq").and_then(Value::as_i64) {
                    out.insert(seq, item);
                }
            }
        }
        Ok(out)
    }

    fn run_fts(con: &Connection, query: &str, candidate_k: usize, filters: &Filters) -> HashMap<i64, usize> {
        let mut ranks = HashMap::new();
        let queries = build_fts_queries(query);
        if queries.is_empty() {
            return ranks;
        }
        let (clauses, filter_args) = filters.sql_clauses("c");
        let extra = if clauses.is_empty() { String::new() } else { format!(" and {}", clauses.join(" and ")) };
        let sql = format!(
            "select memory_fts.rowid from memory_fts join chunks c on c.seq = memory_fts.rowid
             where memory_fts match ?{extra} order by bm25(memory_fts) limit ?"
        );
        let mut rank = 0;
        for expr in queries {
            let mut args = vec![SqlValue::Text(expr)];
            args.extend(filter_args.iter().cloned());
            args.push(SqlValue::Integer(candidate_k as i64));
            let rows: Vec<i64> = match con.prepare(&sql).and_then(|mut stmt| {
                stmt.query_map(params_from_iter(args.iter()), |r| r.get::<_, i64>(0))?.collect::<rusqlite::Result<Vec<_>>>()
            }) {
                Ok(rows) => rows,
                Err(_) => continue,
            };
            for seq in rows {
                if let std::collections::hash_map::Entry::Vacant(slot) = ranks.entry(seq) {
                    rank += 1;
                    slot.insert(rank);
                    if rank >= candidate_k {
                        return ranks;
                    }
                }
            }
        }
        ranks
    }

    pub fn vector_neighbours(&self, query_vector: &[f32], count: usize) -> Result<Vec<(i64, f64)>> {
        let matches = self.vectors().search(query_vector, count).map_err(|err| anyhow!("usearch search: {err}"))?;
        Ok(matches
            .keys
            .iter()
            .zip(matches.distances.iter())
            .map(|(key, distance)| (*key as i64, pyjson::round_to(1.0 - f64::from(*distance), 4)))
            .collect())
    }

    pub fn search(&self, query: &str, query_vector: Option<&[f32]>, limit: usize, mode: &str, filters: &Filters) -> Result<Vec<Value>> {
        let has_filters = filters.any();
        let explicit_kind = !filters.kind.is_empty() || filters.messages_only;
        let base_k = (limit * 12).max(160);
        let mut vec_ranks: HashMap<i64, (usize, f64)> = HashMap::new();
        let mut fts_ranks: HashMap<i64, usize> = HashMap::new();
        let mut chunk_map: HashMap<i64, Map<String, Value>> = HashMap::new();
        {
            let con = self.reader()?;
            let index_size = self.vectors().size();
            if matches!(mode, "hybrid" | "vector") && index_size > 0 {
                if let Some(qvec) = query_vector {
                    let probes: Vec<usize> = if has_filters {
                        vec![index_size.min(base_k.max(400)), index_size.min(2000), index_size.min(8000)]
                    } else {
                        vec![index_size.min(base_k)]
                    };
                    let mut seen_k = 0;
                    for probe_k in probes {
                        if probe_k <= seen_k {
                            break;
                        }
                        seen_k = probe_k;
                        let pairs = self.vector_neighbours(qvec, probe_k)?;
                        let new_seqs: Vec<i64> = pairs.iter().map(|(s, _)| *s).filter(|s| !chunk_map.contains_key(s)).collect();
                        if !new_seqs.is_empty() {
                            chunk_map.extend(Self::fetch_chunks(&con, &new_seqs)?);
                        }
                        vec_ranks.clear();
                        let mut matched = 0;
                        for (seq, sim) in pairs {
                            if chunk_map.get(&seq).is_some_and(|row| filters.matches(row)) {
                                matched += 1;
                                vec_ranks.insert(seq, (matched, sim));
                            }
                        }
                        if matched >= (limit * 3).max(20) {
                            break;
                        }
                    }
                }
            }
            if matches!(mode, "hybrid" | "fts") && !crate::text::py_strip(query).is_empty() {
                fts_ranks = Self::run_fts(&con, query, base_k.max(200), filters);
            }
            let missing: Vec<i64> =
                vec_ranks.keys().chain(fts_ranks.keys()).copied().filter(|s| !chunk_map.contains_key(s)).collect::<HashSet<_>>().into_iter().collect();
            if !missing.is_empty() {
                chunk_map.extend(Self::fetch_chunks(&con, &missing)?);
            }
        }
        let mut scored: Vec<ScoredHit> = Vec::new();
        let all: HashSet<i64> = vec_ranks.keys().chain(fts_ranks.keys()).copied().collect();
        for seq in all {
            let Some(chunk) = chunk_map.get(&seq) else { continue };
            if !filters.matches(chunk) {
                continue;
            }
            let vinfo = vec_ranks.get(&seq);
            let frank = fts_ranks.get(&seq);
            let mut score = 0.0;
            if let Some((rank, _)) = vinfo {
                score += 1.0 / (60.0 + *rank as f64);
            }
            if let Some(rank) = frank {
                score += 0.95 / (60.0 + *rank as f64);
            }
            score *= chunk_rank_multiplier(chunk, explicit_kind);
            let mut item = Map::new();
            item.insert("score".into(), pyjson::float_value(pyjson::round_to(score, 6)));
            item.insert("vector_score".into(), vinfo.map(|(_, s)| pyjson::float_value(*s)).unwrap_or(Value::Null));
            item.insert("vector_rank".into(), vinfo.map(|(r, _)| json!(r)).unwrap_or(Value::Null));
            item.insert("fts_rank".into(), frank.map(|r| json!(r)).unwrap_or(Value::Null));
            for (key, value) in chunk {
                item.insert(key.clone(), value.clone());
            }
            scored.push(ScoredHit { score: pyjson::round_to(score, 6), vector_score: vinfo.map(|(_, s)| *s), item });
        }
        scored.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(b.vector_score.unwrap_or(-1.0).partial_cmp(&a.vector_score.unwrap_or(-1.0)).unwrap_or(std::cmp::Ordering::Equal))
        });
        Ok(scored.into_iter().take(limit).map(|hit| Value::Object(hit.item)).collect())
    }

    pub fn get_thread(&self, thread_id: &str, limit: usize, messages_only: bool) -> Result<Vec<Value>> {
        self.get_thread_window(thread_id, limit, messages_only, ThreadWindow::Head)
    }

    pub fn get_thread_window(&self, thread_id: &str, limit: usize, messages_only: bool, window: ThreadWindow) -> Result<Vec<Value>> {
        let mut args = vec![SqlValue::Text(format!("{}%", escape_like(thread_id)))];
        let mut kind_clause = String::new();
        if messages_only {
            kind_clause = format!(" and kind in ({})", vec!["?"; MESSAGE_KINDS.len()].join(","));
            args.extend(MESSAGE_KINDS.iter().map(|k| SqlValue::Text(k.to_string())));
        }
        let con = self.reader()?;
        let columns = THREAD_COLUMNS.join(", ");
        let thread_filter = format!("thread_id like ? escape '\\' and kind != 'delegation_outcome'{kind_clause}");
        let filtered = format!("select {columns} from chunks where {thread_filter}");
        let sql = match window {
            ThreadWindow::Head => {
                args.push(SqlValue::Integer(limit as i64));
                format!("{filtered} order by created_at, seq limit ?")
            }
            ThreadWindow::Tail => {
                args.push(SqlValue::Integer(limit as i64));
                format!("select * from ({filtered} order by created_at desc, seq desc limit ?) order by created_at, seq")
            }
            ThreadWindow::Around(pivot_seq) => {
                let before = (limit / 2) as i64;
                let after = limit as i64 - before - 1;
                let Some(nearest_seq) = Self::nearest_seq_in(&con, &thread_filter, &args, pivot_seq)? else {
                    return Ok(Vec::new());
                };
                args.extend([
                    SqlValue::Integer(nearest_seq),
                    SqlValue::Integer(before),
                    SqlValue::Integer(after),
                ]);
                format!(
                    "with ordered as (select {columns}, row_number() over (order by created_at, seq) as position
                         from chunks where {thread_filter}),
                     pivot as (select coalesce(
                         (select position from ordered where seq = ? order by position limit 1),
                         0) as position)
                     select {columns} from ordered, pivot
                     where ordered.position between pivot.position - ? and pivot.position + ?
                     order by ordered.position"
                )
            }
        };
        let mut stmt = con.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(args.iter()), |r| row_to_map(r, &THREAD_COLUMNS).map(Value::Object))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    fn nearest_seq_in(con: &Connection, thread_filter: &str, filter_args: &[SqlValue], pivot_seq: i64) -> Result<Option<i64>> {
        let neighbour = |comparison: &str, direction: &str| -> Result<Option<i64>> {
            let sql = format!("select seq from chunks where {thread_filter} and seq {comparison} ? order by seq {direction} limit 1");
            let mut args = filter_args.to_vec();
            args.push(SqlValue::Integer(pivot_seq));
            Ok(con.query_row(&sql, params_from_iter(args.iter()), |r| r.get(0)).optional()?)
        };
        let at_or_below = neighbour("<=", "desc")?;
        let above = neighbour(">", "asc")?;
        Ok(match (at_or_below, above) {
            (Some(below), Some(over)) => {
                let below_gap = i128::from(pivot_seq) - i128::from(below);
                let above_gap = i128::from(over) - i128::from(pivot_seq);
                Some(if above_gap < below_gap { over } else { below })
            }
            (below, over) => below.or(over),
        })
    }

    pub fn stats(&self) -> Result<Value> {
        let snapshot = self.reader()?;
        let con: &Connection = &snapshot;
        let count = |sql: &str| db::count(con, sql).unwrap_or(0);
        let distilled = if db::table_exists(con, "thread_summaries")? { count("select count(*) from thread_summaries") } else { 0 };
        let fixes = if db::table_exists(con, "error_fixes")? { count("select count(*) from error_fixes") } else { 0 };
        let max_seq: Option<i64> = con.query_row("select max(seq) from chunks", [], |r| r.get(0))?;
        Ok(json!({
            "active_generation": db::get_meta(con, "active_generation")?,
            "chunks": count("select count(*) from chunks"),
            "vectors": self.vectors().size(),
            "tombstones": count("select count(*) from tombstones"),
            "ingested_files": count("select count(*) from ingested_files where completed=1"),
            "max_seq": max_seq.unwrap_or(0),
            "distilled_threads": distilled,
            "error_fixes": fixes,
        }))
    }

    pub fn close(&self) -> Result<()> {
        self.save_vectors()
    }
}

pub fn save_index(index: &Index, path: &Path) -> Result<()> {
    let tmp = path.with_extension("usearch.tmp");
    index.save(&tmp.to_string_lossy()).map_err(|err| anyhow!("usearch save: {err}"))?;
    std::fs::File::open(&tmp)?.sync_all()?;
    std::fs::rename(&tmp, path)?;
    if let Some(directory) = path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        std::fs::File::open(directory)?.sync_all()?;
    }
    Ok(())
}
