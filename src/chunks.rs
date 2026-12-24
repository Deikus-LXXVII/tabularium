use crate::db::to_sql;
use crate::pyjson::{self, or, py_str};
use crate::redact::redact_secrets;
use crate::stored_verdict::{StoredVerdict, VERDICT_COLUMNS};
use crate::text::{char_len, char_prefix, py_strip, rfind_chars};
use anyhow::Result;
use rusqlite::types::Value as SqlValue;
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};

pub const CHUNK_MAX_CHARS: usize = 1800;
pub const CHUNK_OVERLAP: usize = 200;

pub fn field_text(value: &Value) -> String {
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
                let current = (to_sql(&meta.project_title), to_sql(&meta.model), to_sql(&meta.status));
                if (prev_proj.clone(), prev_model.clone(), prev_status.clone()) != current {
                    cat.execute(
                        "update memory_chunks set project_id=?, project_title=?, workspace_root=?, provider=?, model=?,
                                status=?, updated_at=? where seq=?",
                        params![
                            to_sql(&meta.project_id),
                            to_sql(&meta.project_title),
                            to_sql(&meta.workspace_root),
                            to_sql(&meta.provider),
                            to_sql(&meta.model),
                            to_sql(&meta.status),
                            to_sql(&meta.updated_at),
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
                to_sql(&meta.thread_id),
                to_sql(&meta.parent_thread_id),
                to_sql(&meta.project_id),
                to_sql(&meta.project_title),
                to_sql(&meta.workspace_root),
                to_sql(&meta.run_id),
                to_sql(&meta.item_id),
                to_sql(&meta.provider),
                to_sql(&meta.model),
                to_sql(&meta.tool_name),
                to_sql(&meta.status),
                file_paths_json,
                to_sql(&meta.created_at),
                to_sql(&meta.updated_at),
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
