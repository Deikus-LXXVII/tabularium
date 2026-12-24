use crate::catalog::{chunk_row_to_json, CHUNK_COLUMNS};
use crate::config::INTERVAL;
use crate::db::{self, get_meta, opt_text, ref_to_json};
use crate::archive_db::{open_index, read_row};
use crate::pyjson::{self, get, py_str, truthy};
use crate::storage::{now_secs, walk_files};
use crate::text::{char_len, char_prefix};
use anyhow::{bail, Result};
use rusqlite::types::Value as SqlValue;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use std::fs;
use std::path::Path;

pub fn dir_stats(path: &Path) -> (u64, u64) {
    if !path.is_dir() {
        return (0, 0);
    }
    walk_files(path).iter().filter_map(|p| fs::metadata(p).ok()).fold((0, 0), |(count, total), meta| (count + 1, total + meta.len()))
}

pub fn require_catalog(root: &Path) -> Result<Connection> {
    let path = root.join("catalog.sqlite");
    if !path.exists() {
        bail!("{} does not exist yet. Run `tabularium index` first.", path.display());
    }
    db::open_ro(&path)
}

fn local_time(epoch: f64) -> String {
    chrono::DateTime::from_timestamp(epoch as i64, 0)
        .map(|dt| dt.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "never".into())
}

pub fn status_lines(root: &Path, exact: bool) -> Result<Vec<String>> {
    let index = open_index(root)?;
    let mut lines = Vec::new();
    let (n_runs, last, slowest): (i64, Option<f64>, Option<f64>) =
        index.query_row("select count(*), max(started), max(seconds) from runs", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    lines.push(format!("archive: {}", root.display()));
    let last_str = last.map(local_time).unwrap_or_else(|| "never".into());
    let slowest_str = slowest.map(pyjson::float_repr).unwrap_or_else(|| "None".into());
    lines.push(format!("runs: {n_runs}, last {last_str}, slowest {slowest_str} s"));
    if let Some(last) = last {
        if now_secs() - last > 6.0 * INTERVAL as f64 {
            lines.push(format!(
                "  STALE: no run for {:.1} h. Is the job installed and the volume mounted?",
                (now_secs() - last) / 3600.0
            ));
        }
    }
    {
        let mut stmt = index.prepare("select store, count(*), sum(size) from files group by store order by store")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let store: String = row.get(0)?;
            let count: i64 = row.get(1)?;
            let size: Option<i64> = row.get(2)?;
            lines.push(format!("  files {store}: {count} files, {:.0} MB", size.unwrap_or(0) as f64 / 1e6));
        }
    }
    let (packed_count, packed_bytes) = dir_stats(&root.join("packed"));
    lines.push(format!("  compressed: {packed_count} files, {:.0} MB on disk", packed_bytes as f64 / 1e6));
    let mut db_files: Vec<_> = fs::read_dir(root.join("db"))
        .map(|e| e.flatten().map(|d| d.path()).filter(|p| p.extension().and_then(|x| x.to_str()) == Some("sqlite")).collect())
        .unwrap_or_else(|_| Vec::new());
    db_files.sort();
    for db_file in db_files {
        let stem = db_file.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        let cached: Option<(i64, i64)> = if exact {
            None
        } else {
            index
                .query_row("select row_count, version_count from db_stats where name=?", [&stem], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?
        };
        let (keys, versions) = match cached {
            Some(found) => found,
            None => {
                let con = db::open_ro(&db_file)?;
                let (versions, keys): (i64, i64) =
                    con.query_row("select count(*), count(distinct tbl || key) from versions", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
                index.execute("insert or replace into db_stats values(?,?,?,?)", params![stem, keys, versions, now_secs()])?;
                (keys, versions)
            }
        };
        let size = fs::metadata(&db_file).map(|m| m.len()).unwrap_or(0);
        lines.push(format!("  db {stem}: {keys} rows, {versions} versions, {:.0} MB", size as f64 / 1e6));
    }
    let (sync_db_count, sync_db_bytes) = dir_stats(&root.join("sync").join("db"));
    let (sync_chunk_count, sync_chunk_bytes) = dir_stats(&root.join("sync").join("chunks"));
    if sync_db_count > 0 || sync_chunk_count > 0 {
        lines.push(format!(
            "  sync segments: db={sync_db_count} ({:.1} MB), chunks={sync_chunk_count} ({:.1} MB)",
            sync_db_bytes as f64 / 1e6,
            sync_chunk_bytes as f64 / 1e6
        ));
    }
    let cat_path = root.join("catalog.sqlite");
    if cat_path.exists() {
        let cat = db::open_ro(&cat_path)?;
        let count = |name: &str| db::count(&cat, &format!("select count(*) from {name}")).unwrap_or(0);
        let last_seq = get_meta(&cat, "last_exported_chunk_seq")?.unwrap_or_else(|| "0".into());
        let thin = get_meta(&cat, "thin_pruned_at")?.filter(|v| !v.is_empty());
        let thin_note = thin.map(|v| format!(", thin-mode pruned {v}")).unwrap_or_default();
        let size = fs::metadata(&cat_path).map(|m| m.len()).unwrap_or(0);
        lines.push(format!(
            "  catalog ({:.0} MB{thin_note}): {} threads, {} runs, {} messages, {} actions, {} subagents, {} memory_chunks (exported_seq={last_seq})",
            size as f64 / 1e6,
            count("threads"),
            count("runs"),
            count("messages"),
            count("actions"),
            count("subagents"),
            count("memory_chunks"),
        ));
    }
    let last_stats: Option<String> = index.query_row("select stats from runs order by started desc limit 1", [], |r| r.get(0)).optional()?;
    if let Some(Value::Object(stats)) = last_stats.as_deref().and_then(pyjson::parse) {
        for (name, value) in stats {
            if let Some(map) = value.as_object() {
                if let Some(Value::Array(tables)) = map.get("skipped_tables") {
                    if !tables.is_empty() {
                        let joined = tables.iter().map(py_str).collect::<Vec<_>>().join(", ");
                        lines.push(format!("  not archived from {name}: {joined}"));
                    }
                }
                if truthy(get(map, "error")) || truthy(get(map, "errors")) {
                    lines.push(format!("  LAST RUN FAILED for {name}: {}", pyjson::spaced(&value)));
                }
            }
        }
    }
    Ok(lines)
}

pub fn latest_rows(root: &Path, db_name: &str, table: &str) -> Result<Vec<Value>> {
    let con = db::open_ro(&root.join("db").join(format!("{db_name}.sqlite")))?;
    let mut stmt = con.prepare("select key, seen_at, row from versions where tbl=?")?;
    let mut rows = stmt.query([table])?;
    let mut out = Vec::new();
    let mut current: Option<(String, String, Vec<u8>)> = None;
    while let Some(row) = rows.next()? {
        let blob: Option<Vec<u8>> = row.get(2)?;
        let Some(blob) = blob else { continue };
        let key: String = row.get(0)?;
        let seen: String = row.get(1)?;
        match current.as_mut() {
            Some((k, best, data)) if *k == key => {
                if seen >= *best {
                    *best = seen;
                    *data = blob;
                }
            }
            _ => {
                if let Some((_, _, data)) = current.take() {
                    out.push(read_row(&data)?);
                }
                current = Some((key, seen, blob));
            }
        }
    }
    if let Some((_, _, data)) = current {
        out.push(read_row(&data)?);
    }
    Ok(out)
}

pub fn list_threads(root: &Path, project: Option<&str>, model: Option<&str>, provider: Option<&str>, limit: i64) -> Result<Vec<Value>> {
    let cat = require_catalog(root)?;
    let mut clauses = Vec::new();
    let mut args: Vec<SqlValue> = Vec::new();
    if let Some(project) = project.filter(|s| !s.is_empty()) {
        clauses.push("(p.title like ? or p.workspace_root like ? or t.project_id = ?)");
        args.extend([SqlValue::Text(format!("%{project}%")), SqlValue::Text(format!("%{project}%")), SqlValue::Text(project.into())]);
    }
    if let Some(model) = model.filter(|s| !s.is_empty()) {
        clauses.push("t.model like ?");
        args.push(SqlValue::Text(format!("%{model}%")));
    }
    if let Some(provider) = provider.filter(|s| !s.is_empty()) {
        clauses.push("(t.default_provider like ? or t.provider_instance_id like ?)");
        args.extend([SqlValue::Text(format!("%{provider}%")), SqlValue::Text(format!("%{provider}%"))]);
    }
    let where_sql = if clauses.is_empty() { String::new() } else { format!("where {}", clauses.join(" and ")) };
    args.push(SqlValue::Integer(limit));
    let sql = format!(
        "select t.thread_id, t.title, p.title, t.default_provider, t.model, t.created_at, t.updated_at, t.parent_thread_id,
                (select count(*) from messages m where m.thread_id = t.thread_id) as msg_cnt,
                (select count(*) from actions a where a.thread_id = t.thread_id
                 and a.type not in ('user_message', 'assistant_message', 'reasoning')) as act_cnt
         from threads t left join projects p on p.project_id = t.project_id
         {where_sql} order by t.updated_at desc limit ?"
    );
    let mut stmt = cat.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(args.iter()), |r| {
        let text = |i: usize| -> rusqlite::Result<String> { Ok(opt_text(r.get_ref(i)?).unwrap_or_default()) };
        Ok(json!({
            "thread_id": text(0)?,
            "title": text(1)?,
            "project": text(2)?,
            "provider": text(3)?,
            "model": text(4)?,
            "created_at": text(5)?,
            "updated_at": text(6)?,
            "parent_thread_id": text(7)?,
            "messages": r.get::<_, i64>(8)?,
            "actions": r.get::<_, i64>(9)?,
        }))
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

pub fn resolve_thread_id(cat: &Connection, prefix: &str) -> Result<String> {
    if let Some(found) = cat.query_row("select thread_id from threads where thread_id = ?", [prefix], |r| r.get::<_, String>(0)).optional()? {
        return Ok(found);
    }
    let mut stmt = cat.prepare("select thread_id from threads where thread_id like ? limit 5")?;
    let matches = stmt.query_map([format!("{prefix}%")], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    match matches.len() {
        1 => Ok(matches[0].clone()),
        0 => bail!("thread not found: {prefix}"),
        _ => bail!("ambiguous thread prefix {prefix}: {}", matches.join(", ")),
    }
}

fn query_objects(cat: &Connection, sql: &str, args: &[SqlValue], names: &[&str]) -> Result<Vec<Value>> {
    let mut stmt = cat.prepare(sql)?;
    let rows = stmt.query_map(params_from_iter(args.iter()), |r| {
        let mut obj = Map::new();
        for (idx, name) in names.iter().enumerate() {
            obj.insert(name.to_string(), ref_to_json(r.get_ref(idx)?));
        }
        Ok(Value::Object(obj))
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

pub fn load_thread_detail(root: &Path, prefix: &str, include_tools: bool, include_reasoning: bool) -> Result<Value> {
    let cat = require_catalog(root)?;
    let thread_id = resolve_thread_id(&cat, prefix)?;
    let tid = [SqlValue::Text(thread_id.clone())];
    let thread = query_objects(
        &cat,
        "select t.thread_id, t.title, p.title, p.workspace_root, t.default_provider, t.model, t.branch, t.created_at, t.updated_at, t.parent_thread_id
         from threads t left join projects p on p.project_id = t.project_id where t.thread_id = ?",
        &tid,
        &["thread_id", "title", "project", "workspace_root", "provider", "model", "branch", "created_at", "updated_at", "parent_thread_id"],
    )?
    .into_iter()
    .next()
    .unwrap_or_else(|| json!({}));
    let mut thread_obj = Map::new();
    for (key, value) in thread.as_object().cloned().unwrap_or_default() {
        thread_obj.insert(key, if value.is_null() { json!("") } else { value });
    }
    let runs = query_objects(
        &cat,
        "select run_id, ordinal, provider, model, status, started_at, completed_at, duration_sec from runs where thread_id=? order by ordinal",
        &tid,
        &["run_id", "ordinal", "provider", "model", "status", "started_at", "completed_at", "duration_sec"],
    )?;
    let messages = query_objects(
        &cat,
        "select message_id, run_id, role, created_at, text, attachment_count from messages where thread_id=? order by created_at",
        &tid,
        &["message_id", "run_id", "role", "created_at", "text", "attachment_count"],
    )?;
    let mut actions = Vec::new();
    if include_tools {
        let mut skip = vec!["user_message", "assistant_message"];
        if !include_reasoning {
            skip.push("reasoning");
        }
        let placeholders = vec!["?"; skip.len()].join(",");
        let mut args = tid.to_vec();
        args.extend(skip.iter().map(|s| SqlValue::Text(s.to_string())));
        actions = query_objects(
            &cat,
            &format!(
                "select item_id, run_id, ordinal, type, tool_name, status, title, started_at, duration_sec, file_path, input_preview, output_preview, summary
                 from actions where thread_id=? and type not in ({placeholders}) order by ordinal"
            ),
            &args,
            &["item_id", "run_id", "ordinal", "type", "tool_name", "status", "title", "started_at", "duration_sec", "file_path", "input_preview", "output_preview", "summary"],
        )?;
    }
    let subagents = query_objects(
        &cat,
        "select subagent_id, child_thread_id, model, role, status, duration_sec, title from subagents where parent_thread_id=? order by started_at",
        &tid,
        &["subagent_id", "child_thread_id", "model", "role", "status", "duration_sec", "title"],
    )?;
    Ok(json!({"thread": thread_obj, "runs": runs, "messages": messages, "actions": actions, "subagents": subagents}))
}

fn s(value: &Value, key: &str) -> String {
    match value.get(key) {
        None | Some(Value::Null) => String::new(),
        Some(other) => py_str(other),
    }
}

fn sp(value: &Value, key: &str) -> String {
    py_str(value.get(key).unwrap_or(&Value::Null))
}

pub fn render_thread_markdown(detail: &Value, full: bool) -> String {
    let t = &detail["thread"];
    let title = if s(t, "title").is_empty() { s(t, "thread_id") } else { s(t, "title") };
    let mut lines = vec![
        format!("# {title}"),
        String::new(),
        format!("- **Thread:** `{}`", s(t, "thread_id")),
        format!("- **Project:** {} (`{}`)", s(t, "project"), s(t, "workspace_root")),
        format!("- **Provider / Model:** `{}` / `{}`", s(t, "provider"), s(t, "model")),
        format!("- **Created / Updated:** `{}` -> `{}`", s(t, "created_at"), s(t, "updated_at")),
    ];
    if !s(t, "parent_thread_id").is_empty() {
        lines.push(format!("- **Parent Thread:** `{}`", s(t, "parent_thread_id")));
    }
    let empty = Vec::new();
    let subagents = detail["subagents"].as_array().unwrap_or(&empty);
    if !subagents.is_empty() {
        lines.extend([String::new(), "## Subagents".into()]);
        for sub in subagents {
            let dur = if sub["duration_sec"].is_null() { "?".to_string() } else { format!("{}s", sp(sub, "duration_sec")) };
            let id = if truthy(&sub["child_thread_id"]) { sp(sub, "child_thread_id") } else { sp(sub, "subagent_id") };
            let label = if truthy(&sub["title"]) { sp(sub, "title") } else { sp(sub, "role") };
            lines.push(format!("- `{id}` [{}] ({}, {dur}): {label}", sp(sub, "model"), sp(sub, "status")));
        }
    }
    let runs = detail["runs"].as_array().unwrap_or(&empty);
    let mut actions_by_run: Vec<(String, Vec<Value>)> = Vec::new();
    for act in detail["actions"].as_array().unwrap_or(&empty) {
        let rid = s(act, "run_id");
        match actions_by_run.iter_mut().find(|(k, _)| *k == rid) {
            Some((_, list)) => list.push(act.clone()),
            None => actions_by_run.push((rid, vec![act.clone()])),
        }
    }
    lines.extend([String::new(), "## Timeline".into()]);
    let mut shown = std::collections::HashSet::new();
    let limit = if full { 100_000 } else { 1200 };
    for msg in detail["messages"].as_array().unwrap_or(&empty) {
        let rid = s(msg, "run_id");
        if let Some(run) = runs.iter().find(|r| s(r, "run_id") == rid).filter(|_| !rid.is_empty()) {
            if shown.insert(rid.clone()) {
                let label = if truthy(&run["model"]) { sp(run, "model") } else { sp(run, "provider") };
                lines.push(format!("\n### Run #{} ({label}, {})", sp(run, "ordinal"), sp(run, "status")));
            }
        }
        let mut body = s(msg, "text");
        let body_len = char_len(&body);
        if body_len > limit {
            body = format!("{}\n... [+{} chars]", char_prefix(&body, limit), body_len - limit);
        }
        lines.extend([format!("\n**{}** `{}`", s(msg, "role").to_uppercase(), sp(msg, "created_at")), String::new(), body]);
        if !rid.is_empty() && s(msg, "role") == "user" {
            if let Some(pos) = actions_by_run.iter().position(|(k, _)| *k == rid) {
                let (_, acts) = actions_by_run.remove(pos);
                for act in acts {
                    let dur = if act["duration_sec"].is_null() { String::new() } else { format!(" {}s", sp(&act, "duration_sec")) };
                    lines.push(format!("- `{}` `{}` ({}{dur}): {}", sp(&act, "type"), sp(&act, "tool_name"), sp(&act, "status"), sp(&act, "summary")));
                    if full && truthy(&act["input_preview"]) {
                        lines.push(format!("  - input: `{}`", char_prefix(&s(&act, "input_preview"), 500)));
                    }
                    if full && truthy(&act["output_preview"]) {
                        lines.push(format!("  - output: `{}`", char_prefix(&s(&act, "output_preview"), 500)));
                    }
                }
            }
        }
    }
    for (rid, remaining) in actions_by_run {
        if !remaining.is_empty() {
            lines.push(format!("\n### Additional actions ({})", if rid.is_empty() { "unassigned" } else { &rid }));
            for act in remaining {
                lines.push(format!("- `{}` `{}` ({}): {}", sp(&act, "type"), sp(&act, "tool_name"), sp(&act, "status"), sp(&act, "summary")));
            }
        }
    }
    lines.join("\n") + "\n"
}

pub fn search_archive(root: &Path, query: &str, kind: Option<&str>, thread: Option<&str>, tool: Option<&str>, limit: i64) -> Result<Vec<Value>> {
    let cat = require_catalog(root)?;
    let mut clauses = vec!["search_fts match ?"];
    let mut extra: Vec<SqlValue> = Vec::new();
    if let Some(kind) = kind.filter(|s| !s.is_empty()) {
        clauses.push("c.kind = ?");
        extra.push(SqlValue::Text(kind.into()));
    }
    if let Some(thread) = thread.filter(|s| !s.is_empty()) {
        clauses.push("c.thread_id like ?");
        extra.push(SqlValue::Text(format!("{thread}%")));
    }
    if let Some(tool) = tool.filter(|s| !s.is_empty()) {
        clauses.push("c.tool_name like ?");
        extra.push(SqlValue::Text(format!("%{tool}%")));
    }
    extra.push(SqlValue::Integer(limit));
    let sql = format!(
        "select c.seq, c.chunk_id, c.kind, c.thread_id, c.project_title, c.model, c.tool_name, c.status, c.created_at,
                snippet(search_fts, 6, '[', ']', '...', 24) as hit
         from search_fts join memory_chunks c on c.seq = search_fts.rowid
         where {} order by bm25(search_fts) limit ?",
        clauses.join(" and ")
    );
    let names = ["seq", "chunk_id", "kind", "thread_id", "project", "model", "tool_name", "status", "created_at", "snippet"];
    let run = |expr: &str| -> Result<Vec<Value>> {
        let mut args = vec![SqlValue::Text(expr.to_string())];
        args.extend(extra.iter().cloned());
        query_objects(&cat, &sql, &args, &names)
    };
    let rows = match run(query) {
        Ok(rows) => rows,
        Err(_) => run(&format!("\"{}\"", query.replace('"', "\"\"")))?,
    };
    Ok(rows
        .into_iter()
        .map(|mut row| {
            if let Value::Object(map) = &mut row {
                for key in ["thread_id", "project", "model", "tool_name", "status", "created_at", "snippet"] {
                    let text = map.get(key).filter(|v| !v.is_null()).map(py_str).unwrap_or_default();
                    let text = if key == "snippet" { text.replace('\n', " ") } else { text };
                    map.insert(key.into(), json!(text));
                }
            }
            row
        })
        .collect())
}

pub fn iter_memory_chunks(root: &Path, since_seq: i64, limit: i64, kind: Option<&str>, thread: Option<&str>, allow_thin: bool) -> Result<Vec<Value>> {
    let cat = require_catalog(root)?;
    if !allow_thin {
        if let Some(thin) = get_meta(&cat, "thin_pruned_at")?.filter(|v| !v.is_empty()) {
            let max = get_meta(&cat, "thin_pruned_max_seq")?
                .filter(|v| !v.is_empty())
                .or(get_meta(&cat, "last_exported_chunk_seq")?)
                .and_then(|v| v.parse::<i64>().ok())
                .unwrap_or(0);
            if since_seq < max {
                bail!("catalog.sqlite is thin-pruned through seq {max} ({thin}); pass since_seq >= {max} or query the Tabularium memory server");
            }
        }
    }
    let mut clauses = vec!["seq > ?"];
    let mut args = vec![SqlValue::Integer(since_seq)];
    if let Some(kind) = kind.filter(|s| !s.is_empty()) {
        clauses.push("kind = ?");
        args.push(SqlValue::Text(kind.into()));
    }
    if let Some(thread) = thread.filter(|s| !s.is_empty()) {
        clauses.push("thread_id like ?");
        args.push(SqlValue::Text(format!("{thread}%")));
    }
    args.push(SqlValue::Integer(limit));
    let sql = format!("select {} from memory_chunks where {} order by seq limit ?", CHUNK_COLUMNS.join(", "), clauses.join(" and "));
    let mut stmt = cat.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(args.iter()), |r| chunk_row_to_json(r).map(Value::Object))?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn usage(count: u64, size: u64) -> Value {
    json!({"files": count, "bytes": size, "mb": pyjson::float_value(pyjson::round_to(size as f64 / 1e6, 2))})
}

pub fn build_sync_plan(root: &Path, remote: &str) -> Value {
    let remote = if remote.is_empty() { "remote:tabularium" } else { remote }.trim_end_matches('/');
    let (chunks_count, chunks_size) = dir_stats(&root.join("sync").join("chunks"));
    let (db_count, db_size) = dir_stats(&root.join("sync").join("db"));
    let (packed_count, packed_size) = dir_stats(&root.join("packed"));
    let mut local = Map::new();
    for rel in ["db", "files", "versions"] {
        let (count, size) = dir_stats(&root.join(rel));
        local.insert(rel.into(), usage(count, size));
    }
    for name in ["index.sqlite", "catalog.sqlite"] {
        let size = fs::metadata(root.join(name)).map(|m| m.len());
        local.insert(name.into(), usage(u64::from(size.is_ok()), size.unwrap_or(0)));
    }
    let chunks_dir = root.join("sync").join("chunks");
    let db_dir = root.join("sync").join("db");
    let packed_dir = root.join("packed");
    json!({
        "root": root.to_string_lossy(),
        "cloud_sync_redacted_immutable": {"sync/chunks": usage(chunks_count, chunks_size)},
        "cloud_sync_raw_private_immutable": {"sync/db": usage(db_count, db_size)},
        "cloud_sync_raw_private_mutable": {"packed": usage(packed_count, packed_size)},
        "local_only_mutable": local,
        "recommended_rclone_commands": {
            "redacted_chunks_for_memory_server_embeddings": format!("rclone copy \"{}\" {remote}/sync/chunks --immutable", chunks_dir.display()),
            "raw_db_segments_private_or_crypt": format!("rclone copy \"{}\" {remote}/sync/db --immutable", db_dir.display()),
            "raw_packed_files_private_or_crypt": format!("rclone copy \"{}\" {remote}/packed", packed_dir.display()),
        },
    })
}
