use crate::check_evidence::{self, PayloadExit};
use crate::config::SYNC_ZSTD_LEVEL;
use crate::db::{self, get_meta, set_meta, to_sql};
use crate::delegation;
use crate::stored_verdict::{self, StoredVerdict, VERDICT_COLUMNS};
use crate::pyjson::{self, get, or, py_str, truthy};
use crate::redact::redact_secrets;
use crate::storage::{now_ns, utc_day, utc_iso_seconds};
use crate::text::{char_len, char_prefix, py_strip, rfind_chars, split_once_after};
use crate::zstd_compat;
use anyhow::{bail, Result};
use chrono::{DateTime, NaiveDateTime};
use rusqlite::types::Value as SqlValue;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

pub const CATALOG_SCHEMA_VERSION: &str = "2";
pub const CHUNK_MAX_CHARS: usize = 1800;
pub const CHUNK_OVERLAP: usize = 200;
pub const EXPORT_BATCH_SIZE: i64 = 25000;

pub const CATALOG_TABLES: [&str; 6] = [
    "projection_projects",
    "orchestration_v2_projection_threads",
    "orchestration_v2_projection_runs",
    "orchestration_v2_projection_subagents",
    "orchestration_v2_projection_messages",
    "orchestration_v2_projection_turn_items",
];

pub const EMBEDDABLE_ACTION_TYPES: [&str; 11] = [
    "command_execution",
    "dynamic_tool",
    "file_change",
    "file_search",
    "web_search",
    "subagent",
    "error",
    "handoff",
    "todo_list",
    "user_input_request",
    "compaction",
];

pub const CHUNK_COLUMNS: [&str; 22] = [
    "seq",
    "chunk_id",
    "content_sha256",
    "redacted",
    "kind",
    "thread_id",
    "parent_thread_id",
    "project_id",
    "project_title",
    "workspace_root",
    "run_id",
    "item_id",
    "provider",
    "model",
    "tool_name",
    "status",
    "file_paths",
    "created_at",
    "updated_at",
    "token_estimate",
    "raw_ref",
    "text",
];

pub type Row = Map<String, Value>;

fn parse_iso(value: &str) -> Option<(i64, bool)> {
    let cleaned = value.replace('Z', "+00:00");
    if let Ok(parsed) = DateTime::parse_from_rfc3339(&cleaned) {
        return Some((parsed.timestamp_micros(), true));
    }
    for format in ["%Y-%m-%dT%H:%M:%S%.f%:z", "%Y-%m-%d %H:%M:%S%.f%:z", "%Y-%m-%dT%H:%M%:z"] {
        if let Ok(parsed) = DateTime::parse_from_str(&cleaned, format) {
            return Some((parsed.timestamp_micros(), true));
        }
    }
    for format in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%dT%H:%M", "%Y-%m-%d %H:%M"] {
        if let Ok(parsed) = NaiveDateTime::parse_from_str(&cleaned, format) {
            return Some((parsed.and_utc().timestamp_micros(), false));
        }
    }
    if let Ok(date) = chrono::NaiveDate::parse_from_str(&cleaned, "%Y-%m-%d") {
        return date.and_hms_opt(0, 0, 0).map(|dt| (dt.and_utc().timestamp_micros(), false));
    }
    None
}

pub fn parse_iso_timestamp(value: &str) -> Option<f64> {
    parse_iso(value).map(|(micros, _)| micros as f64 / 1e6)
}

pub fn parse_iso_duration(started_at: &Value, completed_at: &Value) -> Value {
    let (Some(start), Some(end)) = (started_at.as_str(), completed_at.as_str()) else { return Value::Null };
    if start.is_empty() || end.is_empty() {
        return Value::Null;
    }
    match (parse_iso(start), parse_iso(end)) {
        (Some((a, aware_a)), Some((b, aware_b))) if aware_a == aware_b => {
            pyjson::float_value(pyjson::round_to((b - a) as f64 / 1e6, 3))
        }
        _ => Value::Null,
    }
}

pub fn parse_json_field(raw: &Value) -> Row {
    match raw {
        Value::String(text) if !text.is_empty() => match pyjson::parse(text) {
            Some(Value::Object(map)) => map,
            _ => Row::new(),
        },
        _ => Row::new(),
    }
}

fn as_object(value: &Value) -> Row {
    value.as_object().cloned().unwrap_or_default()
}

fn field_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        other => pyjson::compact(other),
    }
}

pub fn stringify_compact(value: &Value, limit: usize, redact: bool) -> String {
    if value.is_null() {
        return String::new();
    }
    let text = field_text(value);
    let total_len = char_len(&text);
    if redact {
        let window = if total_len > limit + 256 { char_prefix(&text, limit + 256) } else { text.as_str() };
        let cleaned = redact_secrets(window);
        let cleaned_len = char_len(&cleaned);
        if cleaned_len <= limit && total_len <= limit + 256 {
            return cleaned;
        }
        let extra = total_len.saturating_sub(limit);
        if cleaned_len > limit {
            return format!("{}... [+{extra} chars]", char_prefix(&cleaned, limit));
        }
        return format!("{cleaned}... [+{extra} chars]");
    }
    if total_len <= limit {
        return text;
    }
    format!("{}... [+{} chars]", char_prefix(&text, limit), total_len - limit)
}

pub fn extract_file_paths(payload: &Row) -> Vec<String> {
    let mut paths = Vec::new();
    let mut push = |value: &Value| {
        if let Some(text) = value.as_str() {
            if !text.is_empty() {
                paths.push(text.to_string());
            }
        }
    };
    for key in ["fileName", "filePath", "path", "Path", "file_path", "TargetFile", "AbsolutePath"] {
        push(get(payload, key));
    }
    if let Some(input) = get(payload, "input").as_object() {
        for key in ["path", "Path", "file_path", "filePath", "TargetFile", "AbsolutePath", "SearchPath"] {
            push(get(input, key));
        }
    }
    if let Some(files) = get(payload, "files").as_array() {
        for entry in files.iter().take(20) {
            match entry {
                Value::String(_) => push(entry),
                Value::Object(map) => push(or(get(map, "path"), get(map, "fileName"))),
                _ => {}
            }
        }
    }
    let mut seen = HashSet::new();
    paths.into_iter().filter(|p| seen.insert(p.clone())).collect()
}

pub fn split_for_embedding(text: &str, max_chars: usize, overlap: usize) -> Vec<String> {
    let cleaned = py_strip(text);
    if cleaned.is_empty() {
        return Vec::new();
    }
    let chars: Vec<char> = cleaned.chars().collect();
    let total = chars.len();
    if total <= max_chars {
        return vec![cleaned.to_string()];
    }
    let mut chunks = Vec::new();
    let mut start = 0usize;
    while start < total {
        let mut end = total.min(start + max_chars);
        if end < total {
            let floor = start + max_chars / 2;
            let split_at = rfind_chars(&chars, &['\n', '\n'], floor, end)
                .or_else(|| rfind_chars(&chars, &['\n'], floor, end))
                .or_else(|| rfind_chars(&chars, &[' '], floor, end));
            if let Some(split) = split_at {
                if split > start {
                    end = split;
                }
            }
        }
        let part: String = chars[start..end].iter().collect();
        let part = py_strip(&part);
        if !part.is_empty() {
            chunks.push(part.to_string());
        }
        if end >= total {
            break;
        }
        start = (end.saturating_sub(overlap)).max(start + 1);
    }
    chunks
}

pub fn new_generation_id() -> String {
    format!("gen-{}-{:06}", chrono::Utc::now().format("%Y%m%dT%H%M%SZ"), now_ns() % 1_000_000)
}

pub fn open_catalog(root: &Path) -> Result<Connection> {
    let con = db::open_rw(&root.join("catalog.sqlite"))?;
    con.pragma_update(None, "journal_mode", "WAL")?;
    con.pragma_update(None, "synchronous", "NORMAL")?;
    con.execute_batch(
        "create table if not exists meta(key text primary key, value text);
        create table if not exists projects(
            project_id text primary key, title text, workspace_root text,
            created_at text, updated_at text, deleted_at text
        );
        create table if not exists threads(
            thread_id text primary key, project_id text, title text, default_provider text,
            provider_instance_id text, model text, runtime_mode text, interaction_mode text,
            branch text, worktree_path text, parent_thread_id text, created_at text,
            updated_at text, archived_at text, deleted_at text
        );
        create index if not exists idx_threads_updated on threads(updated_at desc);
        create index if not exists idx_threads_project on threads(project_id);
        create index if not exists idx_threads_parent on threads(parent_thread_id);
        create table if not exists runs(
            run_id text primary key, thread_id text, ordinal int, provider text,
            provider_instance_id text, model text, status text, requested_at text,
            started_at text, completed_at text, duration_sec real
        );
        create index if not exists idx_runs_thread on runs(thread_id, ordinal);
        create index if not exists idx_runs_model on runs(model);
        create table if not exists messages(
            message_id text primary key, thread_id text, run_id text, node_id text, role text,
            created_at text, updated_at text, text_len int, attachment_count int, text text
        );
        create index if not exists idx_messages_thread on messages(thread_id, created_at);
        create table if not exists actions(
            item_id text primary key, thread_id text, run_id text, node_id text, parent_item_id text,
            ordinal int, type text, tool_name text, status text, title text, started_at text,
            completed_at text, updated_at text, duration_sec real, file_path text,
            input_preview text, output_preview text, summary text
        );
        create index if not exists idx_actions_thread on actions(thread_id, ordinal);
        create index if not exists idx_actions_type_tool on actions(type, tool_name, status);
        create index if not exists idx_actions_updated on actions(updated_at);
        create table if not exists subagents(
            subagent_id text primary key, parent_thread_id text, child_thread_id text, run_id text,
            provider text, provider_instance_id text, model text, role text, skill text, origin text,
            status text, started_at text, completed_at text, duration_sec real, title text, result_chars int
        );
        create index if not exists idx_subagents_parent on subagents(parent_thread_id);
        create index if not exists idx_subagents_child on subagents(child_thread_id);
        create table if not exists memory_chunks(
            seq integer primary key autoincrement,
            chunk_id text unique not null,
            content_sha256 text not null,
            redacted int not null default 1,
            kind text not null,
            thread_id text, parent_thread_id text, project_id text, project_title text,
            workspace_root text, run_id text, item_id text, provider text, model text,
            tool_name text, status text, file_paths text, created_at text, updated_at text,
            token_estimate int,
            raw_ref text not null,
            text text not null
        );
        create index if not exists idx_chunks_raw_ref on memory_chunks(raw_ref);
        create index if not exists idx_chunks_thread on memory_chunks(thread_id);
        create index if not exists idx_chunks_kind on memory_chunks(kind);
        create table if not exists deleted_chunks(
            seq integer primary key autoincrement,
            chunk_id text not null,
            deleted_seq int,
            deleted_at text not null
        );
        create virtual table if not exists search_fts using fts5(
            chunk_id unindexed, kind unindexed, thread_id unindexed,
            title, tool_name, file_paths, text,
            tokenize='unicode61'
        );
        create table if not exists experiment_files(
            relpath text primary key, size int not null, lines_done int not null, updated_at text
        );",
    )?;
    if !db::column_names(&con, "deleted_chunks")?.iter().any(|c| c == "deleted_seq") {
        con.execute("alter table deleted_chunks add column deleted_seq int", [])?;
    }
    stored_verdict::ensure_verdict_columns(&con, "memory_chunks")?;
    delegation::ensure_delegation_schema(&con)?;
    con.execute("insert or ignore into meta values('schema_version', ?)", [CATALOG_SCHEMA_VERSION])?;
    con.execute("insert or ignore into meta values('catalog_generation', ?)", [new_generation_id()])?;
    Ok(con)
}

fn decode_row(blob: &[u8]) -> Result<Row> {
    let value = crate::archive_db::read_row(blob)?;
    Ok(as_object(&value))
}

fn for_latest_versions(
    arc: &Connection,
    table: &str,
    visit: &mut dyn FnMut(String, String, Row) -> Result<()>,
) -> Result<()> {
    let mut stmt = arc.prepare("select key, seen_at, row from versions where tbl=?")?;
    let mut rows = stmt.query([table])?;
    let mut current: Option<(String, String, Vec<u8>)> = None;
    while let Some(row) = rows.next()? {
        let blob: Option<Vec<u8>> = row.get(2)?;
        let Some(blob) = blob else { continue };
        let key: String = row.get::<_, Option<String>>(0)?.unwrap_or_default();
        let seen_at: String = row.get::<_, Option<String>>(1)?.unwrap_or_default();
        match current.as_mut() {
            Some((prev_key, best_seen, best_blob)) if *prev_key == key => {
                if seen_at >= *best_seen {
                    *best_seen = seen_at;
                    *best_blob = blob;
                }
            }
            _ => {
                if let Some((prev_key, best_seen, best_blob)) = current.take() {
                    visit(prev_key, best_seen, decode_row(&best_blob)?)?;
                }
                current = Some((key, seen_at, blob));
            }
        }
    }
    if let Some((prev_key, best_seen, best_blob)) = current {
        visit(prev_key, best_seen, decode_row(&best_blob)?)?;
    }
    Ok(())
}

type Grouped = HashMap<String, Vec<(String, String, Row)>>;

fn changed_versions(arc: &Connection, since: &str) -> Result<Grouped> {
    let wanted: HashSet<&str> = CATALOG_TABLES.into_iter().collect();
    let mut order: Vec<(String, String)> = Vec::new();
    let mut latest: HashMap<(String, String), (String, Vec<u8>)> = HashMap::new();
    let mut stmt = arc.prepare("select tbl, key, seen_at, row from versions where seen_at >= ?")?;
    let mut rows = stmt.query([since])?;
    while let Some(row) = rows.next()? {
        let tbl: String = row.get::<_, Option<String>>(0)?.unwrap_or_default();
        let blob: Option<Vec<u8>> = row.get(3)?;
        let Some(blob) = blob else { continue };
        if !wanted.contains(tbl.as_str()) {
            continue;
        }
        let key: String = row.get::<_, Option<String>>(1)?.unwrap_or_default();
        let seen_at: String = row.get::<_, Option<String>>(2)?.unwrap_or_default();
        let slot = (tbl, key);
        match latest.get_mut(&slot) {
            Some(prev) => {
                if seen_at >= prev.0 {
                    *prev = (seen_at, blob);
                }
            }
            None => {
                order.push(slot.clone());
                latest.insert(slot, (seen_at, blob));
            }
        }
    }
    let mut grouped: Grouped = CATALOG_TABLES.iter().map(|t| (t.to_string(), Vec::new())).collect();
    for slot in order {
        if let Some((seen_at, blob)) = latest.remove(&slot) {
            let decoded = decode_row(&blob)?;
            grouped.entry(slot.0).or_default().push((slot.1, seen_at, decoded));
        }
    }
    Ok(grouped)
}

fn sql(value: &Value) -> SqlValue {
    to_sql(value)
}

fn upsert_project(cat: &Connection, row: &Row) -> Result<()> {
    cat.execute(
        "insert or replace into projects(project_id, title, workspace_root, created_at, updated_at, deleted_at)
         values(?,?,?,?,?,?)",
        params![
            sql(get(row, "project_id")),
            sql(get(row, "title")),
            sql(get(row, "workspace_root")),
            sql(get(row, "created_at")),
            sql(get(row, "updated_at")),
            sql(get(row, "deleted_at")),
        ],
    )?;
    Ok(())
}

fn object_field(payload: &Row, key: &str) -> Row {
    as_object(get(payload, key))
}

fn upsert_thread(cat: &Connection, row: &Row) -> Result<()> {
    let payload = parse_json_field(get(row, "payload_json"));
    let model_selection = object_field(&payload, "modelSelection");
    let lineage = object_field(&payload, "lineage");
    let mut parent = get(&lineage, "parentThreadId").clone();
    if !truthy(&parent) {
        if let Some(forked) = get(&payload, "forkedFrom").as_object() {
            parent = get(forked, "threadId").clone();
        }
    }
    cat.execute(
        "insert or replace into threads(
            thread_id, project_id, title, default_provider, provider_instance_id, model,
            runtime_mode, interaction_mode, branch, worktree_path, parent_thread_id,
            created_at, updated_at, archived_at, deleted_at
         ) values(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        params![
            sql(get(row, "thread_id")),
            sql(get(row, "project_id")),
            sql(or(get(row, "title"), get(&payload, "title"))),
            sql(get(row, "default_provider")),
            sql(or(get(row, "provider_instance_id"), get(&payload, "providerInstanceId"))),
            sql(get(&model_selection, "model")),
            sql(or(get(row, "runtime_mode"), get(&payload, "runtimeMode"))),
            sql(or(get(row, "interaction_mode"), get(&payload, "interactionMode"))),
            sql(get(&payload, "branch")),
            sql(get(&payload, "worktreePath")),
            sql(&parent),
            sql(or(get(row, "created_at"), get(&payload, "createdAt"))),
            sql(or(get(row, "updated_at"), get(&payload, "updatedAt"))),
            sql(or(get(row, "archived_at"), get(&payload, "archivedAt"))),
            sql(or(get(row, "deleted_at"), get(&payload, "deletedAt"))),
        ],
    )?;
    Ok(())
}

fn upsert_run(cat: &Connection, row: &Row) -> Result<()> {
    let payload = parse_json_field(get(row, "payload_json"));
    let model_selection = object_field(&payload, "modelSelection");
    let started_at = or(get(&payload, "startedAt"), get(row, "requested_at")).clone();
    let completed_at = or(get(row, "completed_at"), get(&payload, "completedAt")).clone();
    cat.execute(
        "insert or replace into runs(
            run_id, thread_id, ordinal, provider, provider_instance_id, model,
            status, requested_at, started_at, completed_at, duration_sec
         ) values(?,?,?,?,?,?,?,?,?,?,?)",
        params![
            sql(get(row, "run_id")),
            sql(get(row, "thread_id")),
            sql(get(row, "ordinal")),
            sql(get(row, "provider")),
            sql(or(get(row, "provider_instance_id"), get(&payload, "providerInstanceId"))),
            sql(get(&model_selection, "model")),
            sql(get(row, "status")),
            sql(or(get(row, "requested_at"), get(&payload, "requestedAt"))),
            sql(&started_at),
            sql(&completed_at),
            sql(&parse_iso_duration(&started_at, &completed_at)),
        ],
    )?;
    Ok(())
}

fn bounded_identifier(candidate: &str) -> String {
    let well_formed = !candidate.is_empty()
        && candidate.len() <= 40
        && candidate.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
    if well_formed { candidate.to_string() } else { String::new() }
}

pub fn role_and_skill(prompt: &str) -> (String, String) {
    let role = if prompt.starts_with("Act as the ") {
        bounded_identifier(split_once_after(prompt, "Act as the ", " sub-agent"))
    } else {
        String::new()
    };
    let skill = if char_prefix(prompt, 200).contains("Use the ") {
        bounded_identifier(split_once_after(prompt, "Use the ", " skill"))
    } else {
        String::new()
    };
    (role, skill)
}

fn upsert_subagent(cat: &Connection, row: &Row) -> Result<()> {
    let payload = parse_json_field(get(row, "payload_json"));
    let prompt = get(&payload, "prompt").as_str().unwrap_or("").to_string();
    let (heuristic_role, skill) = role_and_skill(&prompt);
    let markers = delegation::parse_brief_markers(&prompt);
    let role = markers.route.as_ref().map_or(heuristic_role, |header| header.role.clone());
    let task_kind = markers.route.as_ref().and_then(|header| header.task_kind.clone());
    let route_id = markers.route.map(|header| header.route_id);
    let rework_of = markers.rework_of.join(" ");
    let model_selection = object_field(&payload, "modelSelection");
    let model = or(or(get(&payload, "model"), get(&model_selection, "model")), get(row, "provider")).clone();
    let started_at = or(get(row, "started_at"), get(&payload, "startedAt")).clone();
    let completed_at = or(get(row, "completed_at"), get(&payload, "completedAt")).clone();
    let result = get(&payload, "result");
    let result_chars = if truthy(result) { char_len(&pyjson::spaced(result)) as i64 } else { 0 };
    cat.execute(
        "insert or replace into subagents(
            subagent_id, parent_thread_id, child_thread_id, run_id, provider, provider_instance_id,
            model, role, skill, origin, status, started_at, completed_at, duration_sec, title, result_chars, route_id,
            task_kind, rework_of
         ) values(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        params![
            sql(get(row, "subagent_id")),
            sql(get(row, "thread_id")),
            sql(or(get(row, "child_thread_id"), get(&payload, "childThreadId"))),
            sql(get(row, "run_id")),
            sql(get(row, "provider")),
            sql(or(get(row, "provider_instance_id"), get(&payload, "providerInstanceId"))),
            sql(&model),
            role,
            skill,
            sql(or(get(row, "origin"), get(&payload, "origin"))),
            sql(or(get(row, "status"), get(&payload, "status"))),
            sql(&started_at),
            sql(&completed_at),
            sql(&parse_iso_duration(&started_at, &completed_at)),
            sql(or(get(&payload, "title"), &json!(""))),
            result_chars,
            route_id,
            task_kind,
            rework_of,
        ],
    )?;
    Ok(())
}

pub struct MessageRecord {
    pub message_id: Value,
    pub thread_id: Value,
    pub run_id: Value,
    pub role: Value,
    pub created_at: Value,
    pub updated_at: Value,
    pub text: String,
}

fn upsert_message(cat: &Connection, row: &Row) -> Result<MessageRecord> {
    let payload = parse_json_field(get(row, "payload_json"));
    let text = match get(&payload, "text") {
        Value::String(text) => text.clone(),
        _ => match or(get(row, "search_text"), &json!("")) {
            Value::String(text) => text.clone(),
            other => py_str(other),
        },
    };
    let attachment_count = get(&payload, "attachments").as_array().map(|a| a.len() as i64).unwrap_or(0);
    let record = MessageRecord {
        message_id: get(row, "message_id").clone(),
        thread_id: get(row, "thread_id").clone(),
        run_id: get(row, "run_id").clone(),
        role: or(get(row, "role"), get(&payload, "role")).clone(),
        created_at: or(get(row, "created_at"), get(&payload, "createdAt")).clone(),
        updated_at: or(get(row, "updated_at"), get(&payload, "updatedAt")).clone(),
        text,
    };
    cat.execute(
        "insert or replace into messages(
            message_id, thread_id, run_id, node_id, role, created_at, updated_at,
            text_len, attachment_count, text
         ) values(?,?,?,?,?,?,?,?,?,?)",
        params![
            sql(&record.message_id),
            sql(&record.thread_id),
            sql(&record.run_id),
            sql(get(row, "node_id")),
            sql(&record.role),
            sql(&record.created_at),
            sql(&record.updated_at),
            char_len(&record.text) as i64,
            attachment_count,
            record.text,
        ],
    )?;
    Ok(record)
}

pub struct ActionRecord {
    pub item_id: Value,
    pub thread_id: Value,
    pub run_id: Value,
    pub node_id: Value,
    pub parent_item_id: Value,
    pub ordinal: Value,
    pub item_type: String,
    pub tool_name: String,
    pub status: Value,
    pub title: String,
    pub started_at: Value,
    pub completed_at: Value,
    pub updated_at: Value,
    pub duration_sec: Value,
    pub file_path: String,
    pub input_preview: String,
    pub output_preview: String,
    pub summary: String,
}

pub fn extract_action_record(row: &Row) -> (ActionRecord, Vec<String>, String) {
    let payload = parse_json_field(get(row, "payload_json"));
    let item_type = py_str(or(or(get(row, "type"), get(&payload, "type")), &json!("unknown")));
    let tool_name = match get(&payload, "toolName") {
        value if truthy(value) => py_str(value),
        _ => item_type.clone(),
    };
    let file_paths = extract_file_paths(&payload);
    let file_path = file_paths.first().cloned().unwrap_or_default();
    let started_at = get(&payload, "startedAt").clone();
    let completed_at = get(&payload, "completedAt").clone();
    let updated_at = or(get(row, "updated_at"), get(&payload, "updatedAt")).clone();
    let title = py_str(or(get(&payload, "title"), &json!("")));
    let field = |key: &str| get(&payload, key);
    let compact = |key: &str, limit: usize| stringify_compact(field(key), limit, false);
    let redacted = |key: &str, limit: usize| stringify_compact(field(key), limit, true);
    let mut input_preview = String::new();
    let mut output_preview = String::new();
    let mut redacted_input = String::new();
    let mut redacted_output = String::new();
    let summary;
    match item_type.as_str() {
        "command_execution" => {
            input_preview = compact("input", 1200);
            output_preview = compact("output", 1200);
            redacted_input = redacted("input", 1200);
            redacted_output = redacted("output", 1200);
            summary = if input_preview.is_empty() {
                title.clone()
            } else {
                format!("$ {}", char_prefix(&input_preview, 240))
            };
        }
        "dynamic_tool" => {
            input_preview = compact("input", 1200);
            output_preview = compact("output", 1200);
            redacted_input = redacted("input", 1200);
            redacted_output = redacted("output", 1200);
            let detail = if title.is_empty() { char_prefix(&input_preview, 200).to_string() } else { title.clone() };
            summary = format!("{tool_name}: {detail}");
        }
        "file_change" => {
            input_preview = file_path.clone();
            output_preview = compact("diffStr", 1800);
            redacted_input = file_path.clone();
            redacted_output = redacted("diffStr", 1800);
            summary = if file_path.is_empty() { title.clone() } else { format!("edit {file_path}") };
        }
        "file_search" => {
            input_preview = compact("pattern", 400);
            output_preview = compact("results", 800);
            redacted_input = redacted("pattern", 400);
            redacted_output = redacted("results", 800);
            summary = format!("search files: {input_preview}");
        }
        "web_search" => {
            input_preview = compact("patterns", 400);
            output_preview = compact("results", 800);
            redacted_input = redacted("patterns", 400);
            redacted_output = redacted("results", 800);
            summary = format!("web search: {input_preview}");
        }
        "subagent" => {
            input_preview = compact("prompt", 1200);
            output_preview = compact("result", 1200);
            redacted_input = redacted("prompt", 1200);
            redacted_output = redacted("result", 1200);
            let label = if title.is_empty() { py_str(or(field("childThreadId"), &json!(""))) } else { title.clone() };
            summary = py_strip(&format!("subagent {label}")).to_string();
        }
        "error" => {
            output_preview = compact("failure", 1200);
            redacted_output = redacted("failure", 1200);
            summary = format!("error: {}", char_prefix(&output_preview, 240));
        }
        "handoff" => {
            let handoff = compact("summary", 1200);
            summary = if handoff.is_empty() { title.clone() } else { handoff };
            redacted_output = redacted("summary", 1200);
        }
        "todo_list" => {
            output_preview = compact("steps", 1200);
            redacted_output = redacted("steps", 1200);
            summary = if title.is_empty() { "todo_list".to_string() } else { title.clone() };
        }
        "user_input_request" => {
            input_preview = compact("questions", 800);
            output_preview = compact("questionAnswer", 800);
            redacted_input = redacted("questions", 800);
            redacted_output = redacted("questionAnswer", 800);
            summary = if title.is_empty() { char_prefix(&input_preview, 240).to_string() } else { title.clone() };
        }
        "compaction" => {
            summary = format!(
                "compaction {} -> {}",
                py_str(field("beforeTokenCount")),
                py_str(field("afterTokenCount"))
            );
        }
        "reasoning" | "user_message" | "assistant_message" => {
            summary = compact("text", 600);
        }
        _ => {
            summary = if title.is_empty() {
                stringify_compact(or(field("message"), field("summary")), 600, false)
            } else {
                title.clone()
            };
        }
    }
    let record = ActionRecord {
        item_id: get(row, "turn_item_id").clone(),
        thread_id: get(row, "thread_id").clone(),
        run_id: get(row, "run_id").clone(),
        node_id: get(row, "node_id").clone(),
        parent_item_id: get(row, "parent_item_id").clone(),
        ordinal: get(row, "ordinal").clone(),
        duration_sec: parse_iso_duration(&started_at, &completed_at),
        item_type,
        tool_name,
        status: or(get(row, "status"), get(&payload, "status")).clone(),
        title,
        started_at,
        completed_at,
        updated_at,
        file_path,
        input_preview,
        output_preview,
        summary,
    };
    let chunk_text = format_action_chunk_text(&record, &redacted_input, &redacted_output);
    (record, file_paths, chunk_text)
}

pub fn format_action_chunk_text(record: &ActionRecord, redacted_input: &str, redacted_output: &str) -> String {
    let mut lines = Vec::new();
    let mut header = format!("[{}]", record.item_type);
    if !record.tool_name.is_empty() && record.tool_name != record.item_type {
        header.push_str(&format!(" {}", record.tool_name));
    }
    if truthy(&record.status) {
        header.push_str(&format!(" ({})", py_str(&record.status)));
    }
    if !record.title.is_empty() {
        header.push_str(&format!(": {}", redact_secrets(&record.title)));
    }
    lines.push(header);
    if !record.file_path.is_empty() {
        lines.push(format!("File: {}", record.file_path));
    }
    let input = if redacted_input.is_empty() { redact_secrets(&record.input_preview) } else { redacted_input.to_string() };
    let output =
        if redacted_output.is_empty() { redact_secrets(&record.output_preview) } else { redacted_output.to_string() };
    if !input.is_empty() {
        lines.push(format!("Input: {input}"));
    }
    if !output.is_empty() {
        lines.push(format!("Output: {output}"));
    } else if !record.summary.is_empty() {
        lines.push(redact_secrets(&record.summary));
    }
    lines.join("\n")
}

fn payload_exit(payload: &Value) -> Option<PayloadExit> {
    let mut codes = std::collections::BTreeSet::new();
    for container in std::iter::once(payload).chain(payload.get("item")) {
        for key in ["exitCode", "exit_code"] {
            match container.get(key) {
                None | Some(Value::Null) => {}
                Some(value) => match value.as_i64() {
                    Some(code) => {
                        codes.insert(code);
                    }
                    None => return Some(PayloadExit::Conflicting),
                },
            }
        }
    }
    let mut distinct = codes.into_iter();
    match (distinct.next(), distinct.next()) {
        (None, _) => None,
        (Some(code), None) => Some(PayloadExit::Code(code)),
        (Some(_), Some(_)) => Some(PayloadExit::Conflicting),
    }
}

fn judge_command_payload(payload: &Value, status: &str, workspace_root: &str) -> StoredVerdict {
    let full_field = |key: &str| redact_secrets(&field_text(payload.get(key).unwrap_or(&Value::Null)));
    let exit = payload_exit(payload);
    let judgment = check_evidence::judge_complete_run(&full_field("input"), &full_field("output"), status, workspace_root, exit);
    StoredVerdict::of(&judgment, exit)
}

fn upsert_action(cat: &Connection, row: &Row) -> Result<(ActionRecord, Vec<String>, String, Value)> {
    let (record, file_paths, chunk_text) = extract_action_record(row);
    let action_payload = Value::Object(parse_json_field(get(row, "payload_json")));
    let route_id = delegation::route_id_for_action_payload(&action_payload, &record.item_type, &record.tool_name);
    cat.execute(
        "insert or replace into actions(
            item_id, thread_id, run_id, node_id, parent_item_id, ordinal, type, tool_name,
            status, title, started_at, completed_at, updated_at, duration_sec,
            file_path, input_preview, output_preview, summary
         ) values(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        params![
            sql(&record.item_id),
            sql(&record.thread_id),
            sql(&record.run_id),
            sql(&record.node_id),
            sql(&record.parent_item_id),
            sql(&record.ordinal),
            record.item_type,
            record.tool_name,
            sql(&record.status),
            record.title,
            sql(&record.started_at),
            sql(&record.completed_at),
            sql(&record.updated_at),
            sql(&record.duration_sec),
            record.file_path,
            record.input_preview,
            record.output_preview,
            record.summary,
        ],
    )?;
    if let Some(route_id) = route_id {
        delegation::record_action_route_id(cat, &record.item_id, &route_id)?;
    }
    Ok((record, file_paths, chunk_text, action_payload))
}

#[derive(Clone, Default)]
struct ThreadContext {
    project_id: Option<String>,
    title: String,
    provider: String,
    model: String,
    parent: String,
}

#[derive(Default)]
pub struct ContextCaches {
    projects: HashMap<String, (String, String)>,
    threads: HashMap<String, ThreadContext>,
    runs: HashMap<String, (String, String)>,
}

fn build_context_caches(cat: &Connection) -> Result<ContextCaches> {
    let mut caches = ContextCaches::default();
    let text = |row: &rusqlite::Row, idx: usize| -> rusqlite::Result<String> {
        Ok(row.get_ref(idx).map(db::opt_text)?.unwrap_or_default())
    };
    let mut stmt = cat.prepare("select project_id, title, workspace_root from projects")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        if let Some(pid) = db::opt_text(row.get_ref(0)?) {
            caches.projects.insert(pid, (text(row, 1)?, text(row, 2)?));
        }
    }
    let mut stmt =
        cat.prepare("select thread_id, project_id, title, default_provider, model, parent_thread_id from threads")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        if let Some(tid) = db::opt_text(row.get_ref(0)?) {
            caches.threads.insert(
                tid,
                ThreadContext {
                    project_id: db::opt_text(row.get_ref(1)?),
                    title: text(row, 2)?,
                    provider: text(row, 3)?,
                    model: text(row, 4)?,
                    parent: text(row, 5)?,
                },
            );
        }
    }
    let mut stmt = cat.prepare("select run_id, provider, model from runs")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        if let Some(rid) = db::opt_text(row.get_ref(0)?) {
            caches.runs.insert(rid, (text(row, 1)?, text(row, 2)?));
        }
    }
    Ok(caches)
}

#[derive(Clone, Default)]
pub struct ChunkMeta {
    pub thread_id: Value,
    pub parent_thread_id: Value,
    pub project_id: Value,
    pub project_title: Value,
    pub workspace_root: Value,
    pub run_id: Value,
    pub provider: Value,
    pub model: Value,
    pub item_id: Value,
    pub tool_name: Value,
    pub status: Value,
    pub file_paths: Vec<String>,
    pub created_at: Value,
    pub updated_at: Value,
    pub run_verdict: StoredVerdict,
}

fn build_chunk_metadata(thread_id: &Value, run_id: &Value, caches: &ContextCaches) -> (String, ChunkMeta) {
    let thread = thread_id.as_str().and_then(|tid| caches.threads.get(tid)).cloned().unwrap_or_default();
    let (project_title, workspace_root) = thread
        .project_id
        .as_ref()
        .filter(|pid| !pid.is_empty())
        .and_then(|pid| caches.projects.get(pid))
        .cloned()
        .unwrap_or_default();
    let (run_provider, run_model) = if truthy(run_id) {
        run_id.as_str().and_then(|rid| caches.runs.get(rid)).cloned().unwrap_or_default()
    } else {
        Default::default()
    };
    let meta = ChunkMeta {
        thread_id: thread_id.clone(),
        parent_thread_id: if thread.parent.is_empty() { Value::Null } else { json!(thread.parent) },
        project_id: thread.project_id.map(Value::String).unwrap_or(Value::Null),
        project_title: json!(project_title),
        workspace_root: json!(workspace_root),
        run_id: run_id.clone(),
        provider: json!(if run_provider.is_empty() { thread.provider } else { run_provider }),
        model: json!(if run_model.is_empty() { thread.model } else { run_model }),
        ..Default::default()
    };
    (thread.title, meta)
}

#[allow(clippy::too_many_arguments)]
pub fn sync_entity_chunks(
    cat: &Connection,
    raw_ref: &str,
    base_chunk_id: &str,
    kind: &str,
    title: &str,
    text: &str,
    meta: &ChunkMeta,
    now_iso: &str,
) -> Result<(u64, u64)> {
    let redacted_text = redact_secrets(text);
    let parts = split_for_embedding(&redacted_text, CHUNK_MAX_CHARS, CHUNK_OVERLAP);
    let mut existing: HashMap<String, (i64, String, SqlValue, SqlValue, SqlValue, StoredVerdict)> = HashMap::new();
    {
        let mut stmt = cat.prepare_cached(&format!(
            "select seq, chunk_id, content_sha256, project_title, model, status, {} from memory_chunks where raw_ref=?",
            VERDICT_COLUMNS.join(", ")
        ))?;
        let mut rows = stmt.query([raw_ref])?;
        while let Some(row) = rows.next()? {
            existing.insert(
                row.get(1)?,
                (
                    row.get(0)?,
                    row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    StoredVerdict::from_row(row, 6)?,
                ),
            );
        }
    }
    let mut desired = HashSet::new();
    let (mut upserted, mut unchanged) = (0u64, 0u64);
    let file_paths_value = json!(meta.file_paths);
    let file_paths_json = pyjson::spaced(&file_paths_value);
    let file_paths_text = meta.file_paths.join(" ");
    let clean_title = redact_secrets(title);
    for (idx, part) in parts.iter().enumerate() {
        let chunk_id = if parts.len() == 1 { base_chunk_id.to_string() } else { format!("{base_chunk_id}#{idx}") };
        desired.insert(chunk_id.clone());
        let sha = hex::encode(Sha256::digest(part.as_bytes()));
        if let Some((prev_seq, prev_sha, prev_proj, prev_model, prev_status, prev_verdict)) = existing.get(&chunk_id) {
            if *prev_sha == sha {
                if *prev_verdict != meta.run_verdict {
                    let verdict = &meta.run_verdict;
                    cat.execute(
                        &format!("update memory_chunks set {} where seq=?", VERDICT_COLUMNS.map(|column| format!("{column}=?")).join(", ")),
                        params![
                            verdict.oracle_rules,
                            verdict.check_verdict,
                            verdict.check_normalized,
                            verdict.check_working_dirs,
                            verdict.follow_up_inert,
                            verdict.exit_code,
                            prev_seq,
                        ],
                    )?;
                }
                let current = (sql(&meta.project_title), sql(&meta.model), sql(&meta.status));
                if (prev_proj.clone(), prev_model.clone(), prev_status.clone()) != current {
                    cat.execute(
                        "update memory_chunks set project_id=?, project_title=?, workspace_root=?, provider=?, model=?,
                                status=?, updated_at=? where seq=?",
                        params![
                            sql(&meta.project_id),
                            sql(&meta.project_title),
                            sql(&meta.workspace_root),
                            sql(&meta.provider),
                            sql(&meta.model),
                            sql(&meta.status),
                            sql(&meta.updated_at),
                            prev_seq,
                        ],
                    )?;
                }
                unchanged += 1;
                continue;
            }
            cat.execute("delete from memory_chunks where seq=?", [prev_seq])?;
            cat.execute("delete from search_fts where rowid=?", [prev_seq])?;
        }
        let token_estimate = (char_len(part) / 4).max(1) as i64;
        cat.execute(
            "insert into memory_chunks(
                chunk_id, content_sha256, redacted, kind, thread_id, parent_thread_id,
                project_id, project_title, workspace_root, run_id, item_id, provider, model,
                tool_name, status, file_paths, created_at, updated_at, token_estimate, raw_ref, text,
                oracle_rules, check_verdict, check_normalized, check_working_dirs, follow_up_inert, exit_code
             ) values(?,?,1,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
            params![
                chunk_id,
                sha,
                kind,
                sql(&meta.thread_id),
                sql(&meta.parent_thread_id),
                sql(&meta.project_id),
                sql(&meta.project_title),
                sql(&meta.workspace_root),
                sql(&meta.run_id),
                sql(&meta.item_id),
                sql(&meta.provider),
                sql(&meta.model),
                sql(&meta.tool_name),
                sql(&meta.status),
                file_paths_json,
                sql(&meta.created_at),
                sql(&meta.updated_at),
                token_estimate,
                raw_ref,
                part,
                meta.run_verdict.oracle_rules,
                meta.run_verdict.check_verdict,
                meta.run_verdict.check_normalized,
                meta.run_verdict.check_working_dirs,
                meta.run_verdict.follow_up_inert,
                meta.run_verdict.exit_code,
            ],
        )?;
        let new_seq = cat.last_insert_rowid();
        cat.execute(
            "insert into search_fts(rowid, chunk_id, kind, thread_id, title, tool_name, file_paths, text)
             values(?,?,?,?,?,?,?,?)",
            params![
                new_seq,
                chunk_id,
                kind,
                py_str(or(&meta.thread_id, &json!(""))),
                clean_title,
                py_str(or(&meta.tool_name, &json!(""))),
                file_paths_text,
                part,
            ],
        )?;
        upserted += 1;
    }
    for (stale_id, (stale_seq, ..)) in existing.iter().filter(|(id, _)| !desired.contains(*id)) {
        cat.execute("delete from memory_chunks where seq=?", [stale_seq])?;
        cat.execute("delete from search_fts where rowid=?", [stale_seq])?;
        cat.execute(
            "insert into deleted_chunks(chunk_id, deleted_seq, deleted_at) values(?,?,?)",
            params![stale_id, stale_seq, now_iso],
        )?;
    }
    Ok((upserted, unchanged))
}

pub fn write_immutable_jsonl_zst(tmp_dir: &Path, target: &Path, objects: &[Value]) -> Result<bool> {
    if target.exists() {
        return Ok(false);
    }
    fs::create_dir_all(target.parent().unwrap_or(tmp_dir))?;
    fs::create_dir_all(tmp_dir)?;
    let tmp = tmp_dir.join(format!("{}.{}.zst", std::process::id(), now_ns()));
    zstd_compat::write_file(&tmp, SYNC_ZSTD_LEVEL, |out| {
        for obj in objects {
            out.write_all(pyjson::compact(obj).as_bytes())?;
            out.write_all(b"\n")?;
        }
        Ok(())
    })?;
    fs::rename(&tmp, target)?;
    Ok(true)
}

fn row_value(row: &rusqlite::Row, idx: usize) -> rusqlite::Result<Value> {
    Ok(db::ref_to_json(row.get_ref(idx)?))
}

pub fn chunk_row_to_json(row: &rusqlite::Row) -> rusqlite::Result<Map<String, Value>> {
    let mut obj = Map::new();
    for (idx, col) in CHUNK_COLUMNS.iter().enumerate() {
        obj.insert(col.to_string(), row_value(row, idx)?);
    }
    let paths = obj
        .get("file_paths")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .and_then(pyjson::parse)
        .unwrap_or_else(|| json!([]));
    obj.insert("file_paths".into(), paths);
    let redacted = obj.get("redacted").and_then(Value::as_i64).unwrap_or(0) != 0;
    obj.insert("redacted".into(), json!(redacted));
    Ok(obj)
}

fn exported_chunk_to_json(row: &rusqlite::Row) -> rusqlite::Result<Map<String, Value>> {
    let mut obj = chunk_row_to_json(row)?;
    StoredVerdict::from_row(row, CHUNK_COLUMNS.len())?.insert_into_json(&mut obj);
    Ok(obj)
}

pub fn export_new_chunk_segments(root: &Path, cat: &Connection) -> Result<Value> {
    let generation = get_meta(cat, "catalog_generation")?.unwrap_or_else(new_generation_id);
    set_meta(cat, "catalog_generation", &generation)?;
    let mut cursor_seq: i64 = get_meta(cat, "last_exported_chunk_seq")?.and_then(|v| v.parse().ok()).unwrap_or(0);
    let mut cursor_del: i64 = get_meta(cat, "last_exported_delete_seq")?.and_then(|v| v.parse().ok()).unwrap_or(0);
    let seg_dir = root.join("sync").join("chunks").join(&generation).join(utc_day());
    let tmp_dir = root.join("tmp-catalog");
    if let Ok(entries) = fs::read_dir(&tmp_dir) {
        for entry in entries.flatten() {
            let _ = fs::remove_file(entry.path());
        }
    }
    let (mut exported, mut exported_deletes, mut files_written) = (0i64, 0i64, 0i64);
    let select =
        format!("select {}, {} from memory_chunks where seq > ? order by seq limit ?", CHUNK_COLUMNS.join(", "), VERDICT_COLUMNS.join(", "));
    loop {
        let objects: Vec<Map<String, Value>> = {
            let mut stmt = cat.prepare(&select)?;
            let rows = stmt.query_map(params![cursor_seq, EXPORT_BATCH_SIZE], exported_chunk_to_json)?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        if objects.is_empty() {
            break;
        }
        let seq_of = |obj: &Map<String, Value>| obj.get("seq").and_then(Value::as_i64).unwrap_or(0);
        let seq_from = seq_of(&objects[0]);
        let seq_to = seq_of(&objects[objects.len() - 1]);
        let target = seg_dir.join(format!("{seq_from:09}-{seq_to:09}.jsonl.zst"));
        let count = objects.len() as i64;
        let values: Vec<Value> = objects
            .into_iter()
            .map(|mut obj| {
                obj.insert("op".into(), json!("upsert"));
                obj.insert("generation".into(), json!(generation));
                Value::Object(obj)
            })
            .collect();
        let wrote = write_immutable_jsonl_zst(&tmp_dir, &target, &values)?;
        cursor_seq = seq_to;
        if wrote {
            exported += count;
            files_written += 1;
        }
        set_meta(cat, "last_exported_chunk_seq", &cursor_seq.to_string())?;
        commit_point(cat)?;
    }
    loop {
        let rows: Vec<(i64, String, Value, Value)> = {
            let mut stmt = cat.prepare(
                "select seq, chunk_id, deleted_seq, deleted_at from deleted_chunks where seq > ? order by seq limit ?",
            )?;
            let rows = stmt.query_map(params![cursor_del, EXPORT_BATCH_SIZE], |row| {
                Ok((row.get(0)?, row.get(1)?, row_value(row, 2)?, row_value(row, 3)?))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        if rows.is_empty() {
            break;
        }
        let del_from = rows[0].0;
        let del_to = rows[rows.len() - 1].0;
        let target = seg_dir.join(format!("tombstones-{del_from:09}-{del_to:09}.jsonl.zst"));
        let objects: Vec<Value> = rows
            .iter()
            .map(|(dseq, cid, deleted_seq, deleted_at)| {
                json!({
                    "op": "delete",
                    "generation": generation,
                    "del_seq": dseq,
                    "deleted_seq": deleted_seq,
                    "chunk_id": cid,
                    "deleted_at": deleted_at,
                })
            })
            .collect();
        let wrote = write_immutable_jsonl_zst(&tmp_dir, &target, &objects)?;
        cursor_del = del_to;
        if wrote {
            exported_deletes += rows.len() as i64;
            files_written += 1;
        }
        set_meta(cat, "last_exported_delete_seq", &cursor_del.to_string())?;
        commit_point(cat)?;
    }
    Ok(json!({
        "generation": generation,
        "exported_chunks": exported,
        "exported_deletes": exported_deletes,
        "chunk_segments": files_written,
        "last_seq": cursor_seq,
        "last_del_seq": cursor_del,
    }))
}

fn commit_point(cat: &Connection) -> Result<()> {
    if !cat.is_autocommit() {
        cat.execute_batch("commit; begin")?;
    }
    Ok(())
}

fn primary_db(root: &Path) -> Option<std::path::PathBuf> {
    ["t3code.sqlite", "t3.sqlite"].iter().map(|name| root.join("db").join(name)).find(|p| p.exists())
}

#[derive(Default)]
struct CatalogCounters {
    projects: i64,
    threads: i64,
    runs: i64,
    subagents: i64,
    messages: i64,
    actions: i64,
    upserted: u64,
    unchanged: u64,
    max_seen: String,
}

impl CatalogCounters {
    fn seen(&mut self, seen_at: &str) {
        if seen_at > self.max_seen.as_str() {
            self.max_seen = seen_at.to_string();
        }
    }
}

fn index_message(
    cat: &Connection,
    key: &str,
    row: &Row,
    caches: &ContextCaches,
    now_iso: &str,
    counters: &mut CatalogCounters,
) -> Result<()> {
    let rec = upsert_message(cat, row)?;
    counters.messages += 1;
    if truthy(&rec.message_id) {
        let (thread_title, mut meta) = build_chunk_metadata(&rec.thread_id, &rec.run_id, caches);
        meta.item_id = rec.message_id.clone();
        meta.created_at = rec.created_at.clone();
        meta.updated_at = rec.updated_at.clone();
        let kind = if rec.role.as_str() == Some("user") { "user_message" } else { "assistant_message" };
        let (up, un) = sync_entity_chunks(
            cat,
            &format!("db:t3:orchestration_v2_projection_messages:{key}"),
            &format!("t3:msg:{}", py_str(&rec.message_id)),
            kind,
            &thread_title,
            &rec.text,
            &meta,
            now_iso,
        )?;
        counters.upserted += up;
        counters.unchanged += un;
    }
    Ok(())
}

fn index_action(
    cat: &Connection,
    key: &str,
    row: &Row,
    caches: &ContextCaches,
    now_iso: &str,
    counters: &mut CatalogCounters,
) -> Result<()> {
    let (rec, file_paths, chunk_text, payload) = upsert_action(cat, row)?;
    counters.actions += 1;
    if EMBEDDABLE_ACTION_TYPES.contains(&rec.item_type.as_str()) && truthy(&rec.item_id) {
        let (thread_title, mut meta) = build_chunk_metadata(&rec.thread_id, &rec.run_id, caches);
        meta.item_id = rec.item_id.clone();
        meta.tool_name = json!(rec.tool_name);
        meta.status = rec.status.clone();
        meta.file_paths = file_paths;
        meta.created_at = or(&rec.started_at, &rec.updated_at).clone();
        meta.updated_at = rec.updated_at.clone();
        if rec.item_type == "command_execution" {
            let status = rec.status.as_str().unwrap_or("");
            meta.run_verdict = judge_command_payload(&payload, status, meta.workspace_root.as_str().unwrap_or(""));
        }
        let title = if rec.title.is_empty() { thread_title } else { rec.title.clone() };
        let (up, un) = sync_entity_chunks(
            cat,
            &format!("db:t3:orchestration_v2_projection_turn_items:{key}"),
            &format!("t3:act:{}", py_str(&rec.item_id)),
            &rec.item_type,
            &title,
            &chunk_text,
            &meta,
            now_iso,
        )?;
        counters.upserted += up;
        counters.unchanged += un;
    }
    Ok(())
}

fn catalog_is_thin(catalog_path: &Path) -> bool {
    if !catalog_path.exists() {
        return false;
    }
    db::open_ro(catalog_path)
        .ok()
        .and_then(|con| get_meta(&con, "thin_pruned_at").ok().flatten())
        .is_some_and(|value| !value.is_empty())
}

pub fn sync_catalog(root: &Path, rebuild: bool, export_segments: bool) -> Result<Value> {
    let started = std::time::Instant::now();
    let catalog_path = root.join("catalog.sqlite");
    let db_path = primary_db(root);
    let has_experiments = crate::experiments::has_archived_experiments(root);
    if db_path.is_none() && !has_experiments {
        return Ok(json!({"skipped": "no session database found"}));
    }
    let has_pruned_rows = match &db_path {
        Some(path) => db::open_ro(path)?
            .query_row("select 1 from versions where row is null limit 1", [], |_| Ok(()))
            .optional()?
            .is_some(),
        None => false,
    };
    let thin_marker = catalog_is_thin(&catalog_path);
    if (rebuild || !catalog_path.exists()) && (has_pruned_rows || thin_marker) {
        bail!("cannot build or rebuild catalog from thin-pruned database; restore from cloud sync/chunks or unpruned backup");
    }
    if rebuild && catalog_path.exists() {
        for suffix in ["", "-wal", "-shm"] {
            let _ = fs::remove_file(format!("{}{suffix}", catalog_path.display()));
        }
    }
    let cat = open_catalog(root)?;
    let last_seen = if rebuild { None } else { get_meta(&cat, "last_t3_seen_at")? };
    if db_path.is_some() && last_seen.is_none() && has_pruned_rows {
        bail!("cannot run full catalog build from thin-pruned database; restore from cloud sync/chunks or unpruned backup");
    }
    let now_iso = utc_iso_seconds();
    let mut counters = CatalogCounters { max_seen: last_seen.clone().unwrap_or_default(), ..Default::default() };
    cat.execute_batch("begin")?;
    let body = (|| -> Result<Value> {
        if let Some(path) = &db_path {
            let arc = db::open_ro(path)?;
            match &last_seen {
                None => {
                    for_latest_versions(&arc, "projection_projects", &mut |_, seen, row| {
                        upsert_project(&cat, &row)?;
                        counters.projects += 1;
                        counters.seen(&seen);
                        Ok(())
                    })?;
                    for_latest_versions(&arc, "orchestration_v2_projection_threads", &mut |_, seen, row| {
                        upsert_thread(&cat, &row)?;
                        counters.threads += 1;
                        counters.seen(&seen);
                        Ok(())
                    })?;
                    for_latest_versions(&arc, "orchestration_v2_projection_runs", &mut |_, seen, row| {
                        upsert_run(&cat, &row)?;
                        counters.runs += 1;
                        counters.seen(&seen);
                        Ok(())
                    })?;
                    for_latest_versions(&arc, "orchestration_v2_projection_subagents", &mut |_, seen, row| {
                        upsert_subagent(&cat, &row)?;
                        counters.subagents += 1;
                        counters.seen(&seen);
                        Ok(())
                    })?;
                    commit_point(&cat)?;
                    let caches = build_context_caches(&cat)?;
                    for_latest_versions(&arc, "orchestration_v2_projection_messages", &mut |key, seen, row| {
                        index_message(&cat, &key, &row, &caches, &now_iso, &mut counters)?;
                        counters.seen(&seen);
                        if counters.messages % 2000 == 0 {
                            commit_point(&cat)?;
                        }
                        Ok(())
                    })?;
                    commit_point(&cat)?;
                    for_latest_versions(&arc, "orchestration_v2_projection_turn_items", &mut |key, seen, row| {
                        index_action(&cat, &key, &row, &caches, &now_iso, &mut counters)?;
                        counters.seen(&seen);
                        if counters.actions % 5000 == 0 {
                            commit_point(&cat)?;
                        }
                        Ok(())
                    })?;
                    commit_point(&cat)?;
                }
                Some(since) => {
                    let grouped = changed_versions(&arc, since)?;
                    let rows_of = |table: &str| grouped.get(table).map(Vec::as_slice).unwrap_or(&[]);
                    for (_, seen, row) in rows_of("projection_projects") {
                        upsert_project(&cat, row)?;
                        counters.projects += 1;
                        counters.seen(seen);
                    }
                    for (_, seen, row) in rows_of("orchestration_v2_projection_threads") {
                        upsert_thread(&cat, row)?;
                        counters.threads += 1;
                        counters.seen(seen);
                    }
                    for (_, seen, row) in rows_of("orchestration_v2_projection_runs") {
                        upsert_run(&cat, row)?;
                        counters.runs += 1;
                        counters.seen(seen);
                    }
                    for (_, seen, row) in rows_of("orchestration_v2_projection_subagents") {
                        upsert_subagent(&cat, row)?;
                        counters.subagents += 1;
                        counters.seen(seen);
                    }
                    let caches = build_context_caches(&cat)?;
                    for (key, seen, row) in rows_of("orchestration_v2_projection_messages") {
                        index_message(&cat, key, row, &caches, &now_iso, &mut counters)?;
                        counters.seen(seen);
                    }
                    for (key, seen, row) in rows_of("orchestration_v2_projection_turn_items") {
                        index_action(&cat, key, row, &caches, &now_iso, &mut counters)?;
                        counters.seen(seen);
                    }
                }
            }
        }
        let experiments = crate::experiments::index_experiments(root, &cat, &now_iso)?;
        let delegations = delegation::index_delegations(&cat, &now_iso)?;
        if !counters.max_seen.is_empty() {
            set_meta(&cat, "last_t3_seen_at", &counters.max_seen)?;
        }
        set_meta(&cat, "last_synced_at", &now_iso)?;
        commit_point(&cat)?;
        let mut stats = Map::new();
        let mode = if db_path.is_none() { "experiments" } else if last_seen.is_none() { "full" } else { "incremental" };
        stats.insert("mode".into(), json!(mode));
        stats.insert("projects".into(), json!(counters.projects));
        stats.insert("threads".into(), json!(counters.threads));
        stats.insert("runs".into(), json!(counters.runs));
        stats.insert("subagents".into(), json!(counters.subagents));
        stats.insert("messages".into(), json!(counters.messages));
        stats.insert("actions".into(), json!(counters.actions));
        stats.insert("delegations".into(), json!(delegations.delegations));
        stats.insert("chunks_upserted".into(), json!(counters.upserted + experiments.upserted + delegations.upserted));
        stats.insert("chunks_unchanged".into(), json!(counters.unchanged + experiments.unchanged + delegations.unchanged));
        if experiments.records > 0 {
            stats.insert("colab_experiments".into(), json!(experiments.records));
        }
        if export_segments {
            if let Value::Object(export) = export_new_chunk_segments(root, &cat)? {
                stats.extend(export);
            }
        }
        Ok(Value::Object(stats))
    })();
    if !cat.is_autocommit() {
        if body.is_ok() {
            cat.execute_batch("commit")?;
        } else {
            let _ = cat.execute_batch("rollback");
        }
    }
    let mut stats = body?;
    if let Value::Object(map) = &mut stats {
        map.insert("seconds".into(), pyjson::float_value(pyjson::round_to(started.elapsed().as_secs_f64(), 2)));
    }
    Ok(stats)
}
