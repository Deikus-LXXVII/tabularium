use crate::catalog::parse_iso_timestamp;
use crate::db::{self, opt_text};
use crate::pyjson::{self, float_value, round_to};
use crate::resolution::{Evidence, Resolution};
use crate::server::distillation::{
    bump, distill_thread, ensure_intelligence_schema, index_error_events, index_experiment_failures, is_human_prompt,
    is_trivial_grep_exit1, load_thread_rows, meta_i64, most_common, normalize_error_signature, parse_paths,
    reevaluate_signatures, rx, within_savepoint, EVENTS_SEQ_KEY, EVENT_SEQ_WINDOW, MAX_SEQ_KEY, PROGRESS_KEY,
};
use crate::server::store::{build_fts_queries, register_functions, MemoryStore};
use crate::storage::now_secs;
use crate::text::{char_prefix, compact_snippet, py_strip};
use anyhow::Result;
use regex::Regex;
use rusqlite::types::Value as SqlValue;
use rusqlite::{params, params_from_iter, Connection};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

static OWNER_PUSHBACK_RE: LazyLock<Regex> = LazyLock::new(|| {
    rx(concat!(
        r"(?i)\b(не\s+спрашивай|не\s+трогай|не\s+надо|не\s+делай|не\s+удаляй|зачем\s+ты|почему\s+ты|",
        r"ты\s+забыл|я\s+же\s+говорил|я\s+просил|хватит|перестань|стоп|откати|верни|переделай|",
        r"имел\s+в\s*виду|простым\s+языком|сломал|не\s+так)\b"
    ))
});

static CHROME_INSTALL_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"\b(playwright|brew|pip|npm)\s+install\b"));
static PKILL_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"(?:^|[;&|\n]\s*)(?:sudo\s+)?(pkill|killall)\s+"));
static SLEEP_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"(?:^|[;&|\n]\s*)sleep\s+\d"));

struct RefreshPlan {
    watermark: i64,
    target: i64,
    latest: i64,
    threads: Vec<String>,
}

fn plan_refresh(store: &MemoryStore) -> Result<Option<RefreshPlan>> {
    let writer = store.writer();
    let con: &Connection = &writer;
    ensure_intelligence_schema(con)?;
    let watermark = meta_i64(con, MAX_SEQ_KEY)?;
    let latest: i64 = con.query_row("select coalesce(max(seq), 0) from chunks", [], |r| r.get(0))?;
    let progress = db::get_meta(con, PROGRESS_KEY)?.and_then(|raw| {
        let (target, cursor) = raw.split_once(':')?;
        Some((target.parse::<i64>().ok()?, cursor.to_string()))
    });
    let (target, cursor) = match progress {
        Some((target, cursor)) if target > watermark => (target, cursor),
        _ => (latest, String::new()),
    };
    if target <= watermark && meta_i64(con, EVENTS_SEQ_KEY)? >= latest {
        return Ok(None);
    }
    let mut stmt = con.prepare(
        "select distinct thread_id from chunks
         where seq > ?1 and seq <= ?2 and kind != 'delegation_outcome' and thread_id is not null and thread_id != '' and thread_id > ?3
         order by thread_id",
    )?;
    let threads = stmt.query_map(params![watermark, target, cursor], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(Some(RefreshPlan { watermark, target, latest, threads }))
}

fn index_events_progressively(store: &MemoryStore, latest: i64) -> Result<()> {
    loop {
        let writer = store.writer();
        let con: &Connection = &writer;
        let done = meta_i64(con, EVENTS_SEQ_KEY)?;
        if done >= latest {
            return Ok(());
        }
        let through = (done + EVENT_SEQ_WINDOW).min(latest);
        within_savepoint(con, "intelligence_events", || {
            let signatures = index_error_events(con, done, through)?;
            reevaluate_signatures(con, &signatures)?;
            db::set_meta(con, EVENTS_SEQ_KEY, &through.to_string())
        })?;
    }
}

pub fn refresh_intelligence(store: &MemoryStore) -> Result<Value> {
    let Some(plan) = plan_refresh(store)? else {
        let watermark = meta_i64(&*store.reader()?, MAX_SEQ_KEY)?;
        return Ok(json!({"updated_threads": 0, "new_error_fixes": 0, "watermark": watermark}));
    };
    let mut updated = 0;
    let mut new_fixes = 0;
    if plan.target > plan.watermark {
        for tid in &plan.threads {
            let writer = store.writer();
            let con: &Connection = &writer;
            let outcome = within_savepoint(con, "intelligence_thread", || {
                let rows = load_thread_rows(con, tid)?;
                let outcome = if rows.is_empty() { None } else { Some(distill_thread(con, tid, &rows)?) };
                if let Some(outcome) = &outcome {
                    reevaluate_signatures(con, &outcome.signatures)?;
                }
                db::set_meta(con, PROGRESS_KEY, &format!("{}:{tid}", plan.target))?;
                Ok(outcome)
            })?;
            if let Some(outcome) = outcome {
                new_fixes += outcome.new_fixes;
                updated += 1;
            }
        }
        let writer = store.writer();
        let con: &Connection = &writer;
        within_savepoint(con, "intelligence_finish", || {
            new_fixes += index_experiment_failures(con, plan.watermark, plan.target)?;
            con.execute("delete from meta where key = ?", [PROGRESS_KEY])?;
            db::set_meta(con, MAX_SEQ_KEY, &plan.target.to_string())
        })?;
    }
    index_events_progressively(store, plan.latest)?;
    Ok(json!({"updated_threads": updated, "new_error_fixes": new_fixes, "watermark": plan.target.max(plan.watermark)}))
}

fn json_list(raw: &Option<String>) -> Value {
    match raw.as_deref().filter(|s| !s.is_empty()).and_then(pyjson::parse) {
        Some(Value::Array(items)) => Value::Array(items),
        _ => json!([]),
    }
}

#[derive(Clone, Copy, Debug)]
pub enum ProjectScope<'a> {
    Contains(&'a str),
    Titles(&'a [String]),
}

fn project_scope_clause(column: &str, scope: ProjectScope) -> Option<(String, Vec<SqlValue>)> {
    match scope {
        ProjectScope::Contains("") => None,
        ProjectScope::Contains(project) => Some((format!("instr(py_lower({column}), ?) > 0"), vec![SqlValue::Text(project.to_lowercase())])),
        ProjectScope::Titles([]) => Some(("1 = 0".to_string(), Vec::new())),
        ProjectScope::Titles(titles) => Some((
            format!("{column} in ({})", vec!["?"; titles.len()].join(",")),
            titles.iter().cloned().map(SqlValue::Text).collect(),
        )),
    }
}

pub fn search_distilled(store: &MemoryStore, query: &str, limit: usize, project: &str, since: &str) -> Result<Vec<Value>> {
    search_distilled_scoped(store, query, limit, ProjectScope::Contains(project), since)
}

pub fn search_distilled_scoped(store: &MemoryStore, query: &str, limit: usize, scope: ProjectScope, since: &str) -> Result<Vec<Value>> {
    let now = now_secs();
    let snapshot = store.reader()?;
    let con: &Connection = &snapshot;
    let mut clauses = Vec::new();
    let mut args: Vec<SqlValue> = Vec::new();
    if let Some((clause, clause_args)) = project_scope_clause("ts.project_title", scope) {
        clauses.push(clause);
        args.extend(clause_args);
    }
    if !since.is_empty() {
        clauses.push("coalesce(ts.updated_at, '') >= ?".to_string());
        args.push(SqlValue::Text(since.to_string()));
    }
    let columns = "ts.thread_id, ts.project_title, ts.started_at, ts.updated_at, ts.turns, ts.models, ts.files_touched,
                   ts.goal, ts.outcomes, ts.decisions, ts.errors_count, ts.failed_approaches";
    type Row = (String, Option<String>, Option<String>, Option<String>, Option<i64>, Option<String>, Option<String>, Option<String>, Option<String>, Option<String>, Option<i64>, Option<String>);
    let map_row = |r: &rusqlite::Row| -> rusqlite::Result<Row> {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?, r.get(10)?, r.get(11)?))
    };
    let mut ranked: Vec<(f64, Row)> = Vec::new();
    if py_strip(query).is_empty() {
        let where_sql = if clauses.is_empty() { String::new() } else { format!("where {}", clauses.join(" and ")) };
        let mut all_args = args.clone();
        all_args.push(SqlValue::Integer(limit as i64));
        let sql = format!("select {columns} from thread_summaries ts {where_sql} order by ts.updated_at desc limit ?");
        let mut stmt = con.prepare(&sql)?;
        for row in stmt.query_map(params_from_iter(all_args.iter()), map_row)? {
            ranked.push((1.0, row?));
        }
    } else {
        let queries = build_fts_queries(query);
        let extra = if clauses.is_empty() { String::new() } else { format!(" and {}", clauses.join(" and ")) };
        let sql = format!(
            "select {columns} from distilled_fts join thread_summaries ts on ts.thread_id = distilled_fts.thread_id
             where distilled_fts match ?{extra} order by bm25(distilled_fts) limit ?"
        );
        let mut seen: HashMap<String, (f64, Row)> = HashMap::new();
        let mut order: Vec<String> = Vec::new();
        let tiers = queries.len();
        for (tier, expr) in queries.into_iter().enumerate() {
            let mut all_args = vec![SqlValue::Text(expr)];
            all_args.extend(args.iter().cloned());
            all_args.push(SqlValue::Integer((limit * 6).max(40) as i64));
            let Ok(mut stmt) = con.prepare(&sql) else { continue };
            let Ok(rows) = stmt.query_map(params_from_iter(all_args.iter()), map_row) else { continue };
            let rows: Vec<Row> = match rows.collect::<rusqlite::Result<Vec<_>>>() {
                Ok(rows) => rows,
                Err(_) => continue,
            };
            for (rank, row) in rows.into_iter().enumerate() {
                if seen.contains_key(&row.0) {
                    continue;
                }
                let age_days = row.3.as_deref().and_then(parse_iso_timestamp).map(|ts| ((now - ts) / 86400.0).max(0.0)).unwrap_or(30.0);
                let recency = 1.0 / (1.0 + age_days / 14.0);
                let boost = if tier == 0 && tiers > 1 { 1.25 } else { 1.0 };
                let score = round_to((boost / (20.0 + (rank + 1) as f64)) * (0.65 + 0.35 * recency), 6);
                order.push(row.0.clone());
                seen.insert(row.0.clone(), (score, row));
            }
        }
        let mut items: Vec<(usize, (f64, Row))> =
            order.iter().enumerate().filter_map(|(i, tid)| seen.remove(tid).map(|v| (i, v))).collect();
        items.sort_by(|a, b| b.1 .0.partial_cmp(&a.1 .0).unwrap_or(std::cmp::Ordering::Equal).then(a.0.cmp(&b.0)));
        ranked = items.into_iter().take(limit).map(|(_, v)| v).collect();
    }
    Ok(ranked
        .into_iter()
        .map(|(score, row)| {
            let files = json_list(&row.6);
            json!({
                "score": float_value(score),
                "thread_id": row.0,
                "project": row.1.unwrap_or_default(),
                "started_at": char_prefix(&row.2.unwrap_or_default(), 16),
                "updated_at": char_prefix(&row.3.unwrap_or_default(), 16),
                "turns": row.4,
                "models": json_list(&row.5),
                "files": Value::Array(files.as_array().map(|a| a.iter().take(6).cloned().collect()).unwrap_or_default()),
                "goal": row.7.unwrap_or_default(),
                "outcomes": row.8.unwrap_or_default(),
                "decisions": row.9.unwrap_or_default(),
                "errors_count": row.10,
                "failed_approaches": json_list(&row.11),
            })
        })
        .collect())
}

pub fn get_project_passports(store: &MemoryStore, limit_outcomes: usize) -> Result<Vec<Value>> {
    let cutoff = (chrono::Utc::now() - chrono::Duration::days(7)).format("%Y-%m-%dT%H:%M:%SZ").to_string();
    type PassportRow = (String, String, String, i64, String, String, String, String, i64);
    let rows: Vec<PassportRow> = {
        let con = store.reader()?;
        let mut stmt = con.prepare(
            "select thread_id, coalesce(nullif(project_title, ''), 'No project'), coalesce(updated_at, ''),
                    coalesce(turns, 0), coalesce(models, '[]'), coalesce(files_touched, '[]'), coalesce(goal, ''),
                    coalesce(outcomes, ''), coalesce(errors_count, 0)
             from thread_summaries order by updated_at desc",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    struct Entry {
        project: String,
        threads: i64,
        active_7d: i64,
        turns: i64,
        errors: i64,
        last_activity: String,
        models: Vec<(String, usize)>,
        files: Vec<(String, usize)>,
        recent: Vec<Value>,
        first_seen: usize,
    }
    let mut by_proj: Vec<Entry> = Vec::new();
    for (tid, proj, updated, turns, models_json, files_json, goal, outcomes, errors) in rows {
        let position = match by_proj.iter().position(|e| e.project == proj) {
            Some(pos) => pos,
            None => {
                by_proj.push(Entry {
                    project: proj.clone(),
                    threads: 0,
                    active_7d: 0,
                    turns: 0,
                    errors: 0,
                    last_activity: updated.clone(),
                    models: Vec::new(),
                    files: Vec::new(),
                    recent: Vec::new(),
                    first_seen: by_proj.len(),
                });
                by_proj.len() - 1
            }
        };
        let entry = &mut by_proj[position];
        entry.threads += 1;
        entry.turns += turns;
        entry.errors += errors;
        if updated >= cutoff {
            entry.active_7d += 1;
        }
        if updated > entry.last_activity {
            entry.last_activity = updated.clone();
        }
        for model in parse_paths(&models_json) {
            bump(&mut entry.models, &model);
        }
        for file in parse_paths(&files_json) {
            bump(&mut entry.files, &file);
        }
        if entry.recent.len() < limit_outcomes && !tid.starts_with("thread:delegated-task:") && (!goal.is_empty() || !outcomes.is_empty()) {
            entry.recent.push(json!({
                "thread_id": tid,
                "updated_at": char_prefix(&updated, 16),
                "goal": compact_snippet(&goal, 180),
                "outcomes": compact_snippet(&outcomes, 260),
            }));
        }
    }
    by_proj.sort_by(|a, b| b.active_7d.cmp(&a.active_7d).then(b.turns.cmp(&a.turns)).then(a.first_seen.cmp(&b.first_seen)));
    Ok(by_proj
        .into_iter()
        .map(|e| {
            json!({
                "project": e.project,
                "threads": e.threads,
                "active_7d": e.active_7d,
                "turns": e.turns,
                "errors": e.errors,
                "last_activity": char_prefix(&e.last_activity, 16),
                "top_models": most_common(&e.models, 4),
                "top_files": most_common(&e.files, 6),
                "recent_threads": e.recent,
            })
        })
        .collect())
}

pub fn search_error_fixes(store: &MemoryStore, query: &str, limit: usize, project: &str) -> Result<Vec<Value>> {
    search_error_fixes_scoped(store, query, limit, ProjectScope::Contains(project))
}

const RESOLUTION_ORDER_SQL: &str =
    "case ef.resolution when 'verified' then 0 when 'attempted' then 1 when 'suggested' then 2 else 3 end";

pub fn search_error_fixes_filtered(
    store: &MemoryStore,
    query: &str,
    limit: usize,
    project: &str,
    minimum: Option<Resolution>,
) -> Result<Vec<Value>> {
    search_error_fixes_in_scope(store, query, limit, ProjectScope::Contains(project), minimum)
}

pub fn search_error_fixes_scoped(store: &MemoryStore, query: &str, limit: usize, scope: ProjectScope) -> Result<Vec<Value>> {
    search_error_fixes_in_scope(store, query, limit, scope, None)
}

pub fn search_error_fixes_in_scope(
    store: &MemoryStore,
    query: &str,
    limit: usize,
    scope: ProjectScope,
    minimum: Option<Resolution>,
) -> Result<Vec<Value>> {
    let snapshot = store.reader()?;
    let con: &Connection = &snapshot;
    let mut clauses = Vec::new();
    let mut args: Vec<SqlValue> = Vec::new();
    if let Some((clause, clause_args)) = project_scope_clause("ef.project_title", scope) {
        clauses.push(clause);
        args.extend(clause_args);
    }
    if minimum.is_some() {
        let allowed: Vec<String> =
            Resolution::admitted_by(minimum).iter().map(|resolution| format!("'{}'", resolution.as_str())).collect();
        clauses.push(format!("ef.resolution in ({})", allowed.join(",")));
    }
    let columns = "ef.signature, ef.project_title, ef.thread_id, ef.created_at, ef.tool_name, ef.error_snippet, ef.fix_summary,
                   ef.files_changed, ef.resolution, ef.evidence, ef.confidence, ef.source_ref, ef.category";
    type Row = (
        String,
        Option<String>,
        String,
        Option<String>,
        Option<String>,
        String,
        String,
        Option<String>,
        String,
        Option<String>,
        String,
        Option<String>,
        String,
    );
    let map_row = |r: &rusqlite::Row| -> rusqlite::Result<Row> {
        Ok((
            r.get(0)?,
            r.get(1)?,
            r.get(2)?,
            r.get(3)?,
            r.get(4)?,
            r.get(5)?,
            r.get(6)?,
            r.get(7)?,
            r.get(8)?,
            r.get(9)?,
            r.get(10)?,
            r.get(11)?,
            r.get(12)?,
        ))
    };
    let mut rows: Vec<Row> = Vec::new();
    if py_strip(query).is_empty() {
        let where_sql = if clauses.is_empty() { String::new() } else { format!("where {}", clauses.join(" and ")) };
        let mut all_args = args.clone();
        all_args.push(SqlValue::Integer(limit as i64));
        let mut stmt = con.prepare(&format!(
            "select {columns} from error_fixes ef {where_sql} order by {RESOLUTION_ORDER_SQL}, ef.created_at desc limit ?"
        ))?;
        for row in stmt.query_map(params_from_iter(all_args.iter()), map_row)? {
            rows.push(row?);
        }
    } else {
        let extra = if clauses.is_empty() { String::new() } else { format!(" and {}", clauses.join(" and ")) };
        let sql = format!(
            "select {columns} from error_fixes_fts join error_fixes ef on ef.fix_id = error_fixes_fts.rowid
             where error_fixes_fts match ?{extra} order by {RESOLUTION_ORDER_SQL}, bm25(error_fixes_fts) limit ?"
        );
        let candidate_cap = (limit * 8).max(64);
        let mut candidates: Vec<(usize, usize, Row)> = Vec::new();
        for (tier, expr) in build_fts_queries(query).into_iter().enumerate() {
            let mut all_args = vec![SqlValue::Text(expr)];
            all_args.extend(args.iter().cloned());
            all_args.push(SqlValue::Integer(candidate_cap as i64));
            let Ok(mut stmt) = con.prepare(&sql) else { continue };
            let hits: Vec<Row> = match stmt.query_map(params_from_iter(all_args.iter()), map_row).and_then(|r| r.collect()) {
                Ok(hits) => hits,
                Err(_) => continue,
            };
            candidates.extend(hits.into_iter().enumerate().map(|(rank, hit)| (tier, rank, hit)));
        }
        candidates.sort_by_key(|(tier, rank, row)| (Resolution::parse(&row.8).unwrap_or(Resolution::Suggested).display_rank(), *tier, *rank));
        let mut seen = HashSet::new();
        for (_, _, hit) in candidates {
            if seen.insert((hit.0.clone(), hit.2.clone())) {
                rows.push(hit);
            }
        }
    }
    Ok(rows
        .into_iter()
        .take(limit)
        .map(|r| {
            let resolution = Resolution::parse(&r.8).unwrap_or(Resolution::Suggested);
            let evidence = r.9.as_deref().and_then(pyjson::parse).map(|v| Evidence::from_json(&v)).unwrap_or_default();
            let source = r.11.clone().unwrap_or_else(|| format!("{}@", r.2));
            let mut item = json!({
                "signature": r.0,
                "project": r.1.unwrap_or_default(),
                "thread_id": r.2,
                "date": char_prefix(&r.3.unwrap_or_default(), 16),
                "tool": r.4.unwrap_or_default(),
                "error": r.5,
                "fix": r.6,
                "files": json_list(&r.7),
                "resolution": resolution.as_str(),
                "evidence": evidence.to_json(),
                "confidence": r.10,
                "source_ref": source,
                "category": r.12,
            });
            if let Some(warning) = resolution.warning() {
                item["warning"] = json!(warning);
            }
            item
        })
        .collect())
}

fn open_snapshot(store: &MemoryStore) -> Result<Connection> {
    let con = db::open_ro(&store.db_path)?;
    register_functions(&con)?;
    Ok(con)
}

pub fn model_analytics_on(con: &Connection, days: i64) -> Result<Value> {
    let cutoff = (chrono::Utc::now() - chrono::Duration::days(days.max(1))).format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let mut stmt = con.prepare(
        "select coalesce(provider, '?'), coalesce(model, '?'), count(distinct run_id) as runs, count(distinct thread_id) as threads,
                sum(case when kind='assistant_message' then 1 else 0 end),
                sum(case when kind not in ('user_message','assistant_message','error') then 1 else 0 end),
                sum(case when kind not in ('user_message','assistant_message','error') and status='failed' then 1 else 0 end),
                sum(case when kind='error' then 1 else 0 end)
         from chunks where coalesce(created_at, '') >= ? and kind != 'delegation_outcome'
         group by coalesce(provider, '?'), coalesce(model, '?') order by runs desc",
    )?;
    let model_rows = stmt
        .query_map([&cutoff], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, Option<i64>>(4)?.unwrap_or(0),
                r.get::<_, Option<i64>>(5)?.unwrap_or(0),
                r.get::<_, Option<i64>>(6)?.unwrap_or(0),
                r.get::<_, Option<i64>>(7)?.unwrap_or(0),
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut stmt = con.prepare(
        "select coalesce(nullif(project_title, ''), 'No project'), coalesce(model, '?'), count(distinct run_id) as runs,
                sum(case when kind not in ('user_message','assistant_message','error') then 1 else 0 end),
                sum(case when kind not in ('user_message','assistant_message','error') and status='failed' then 1 else 0 end)
         from chunks where coalesce(created_at, '') >= ? and kind != 'delegation_outcome'
         group by coalesce(nullif(project_title, ''), 'No project'), coalesce(model, '?')
         having runs >= 3 order by runs desc limit 40",
    )?;
    let proj_rows = stmt
        .query_map([&cutoff], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                r.get::<_, Option<i64>>(4)?.unwrap_or(0),
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut owner_turns: HashMap<(String, String), i64> = HashMap::new();
    let mut pushbacks: HashMap<(String, String), i64> = HashMap::new();
    let mut last_asst: HashMap<String, (String, String)> = HashMap::new();
    let mut stmt = con.prepare(
        "select thread_id, kind, coalesce(provider, '?'), coalesce(model, '?'), length(coalesce(text, '')), substr(coalesce(text, ''), 1, 2000)
         from chunks where coalesce(created_at, '') >= ? and kind in ('user_message', 'assistant_message')
           and coalesce(parent_thread_id, '') = '' and thread_id not like 'thread:delegated-task:%'
         order by thread_id, created_at, seq",
    )?;
    let mut rows = stmt.query([&cutoff])?;
    while let Some(r) = rows.next()? {
        let tid = opt_text(r.get_ref(0)?).unwrap_or_default();
        let kind: String = r.get(1)?;
        let key = (r.get::<_, String>(2)?, r.get::<_, String>(3)?);
        let text_len: i64 = r.get(4)?;
        let head = opt_text(r.get_ref(5)?).unwrap_or_default();
        if kind == "assistant_message" {
            last_asst.insert(tid, key);
        } else if is_human_prompt(&head, &tid) {
            if let Some(prev) = last_asst.get(&tid) {
                *owner_turns.entry(prev.clone()).or_insert(0) += 1;
                if text_len < 2000 && OWNER_PUSHBACK_RE.is_match(&head) {
                    *pushbacks.entry(prev.clone()).or_insert(0) += 1;
                }
            }
        }
    }
    let pct = |num: i64, den: i64, places: usize| if den > 0 { round_to(100.0 * num as f64 / den as f64, places) } else { 0.0 };
    let models: Vec<Value> = model_rows
        .into_iter()
        .filter(|row| row.2 >= 1)
        .map(|(prov, model, runs, threads, asst, calls, fails, sys)| {
            let key = (prov.clone(), model.clone());
            let turns = owner_turns.get(&key).copied().unwrap_or(0);
            let pushes = pushbacks.get(&key).copied().unwrap_or(0);
            json!({
                "provider": prov,
                "model": model,
                "runs": runs,
                "threads": threads,
                "assistant_turns": asst,
                "tool_calls": calls,
                "tool_failures": fails,
                "tool_fail_pct": float_value(pct(fails, calls, 2)),
                "system_errors": sys,
                "owner_followups": turns,
                "owner_pushbacks": pushes,
                "pushback_pct": float_value(pct(pushes, turns, 1)),
            })
        })
        .collect();
    let by_project: Vec<Value> = proj_rows
        .into_iter()
        .map(|(proj, model, runs, calls, fails)| {
            json!({
                "project": proj,
                "model": model,
                "runs": runs,
                "tool_calls": calls,
                "tool_failures": fails,
                "tool_fail_pct": float_value(pct(fails, calls, 2)),
            })
        })
        .collect();
    Ok(json!({"window_days": days, "since": cutoff, "models": models, "by_project": by_project}))
}

pub fn compute_model_analytics(store: &MemoryStore, days: i64) -> Result<Value> {
    model_analytics_on(&open_snapshot(store)?, days)
}

fn top_counts(counter: &[(String, usize)], limit: usize) -> Vec<(String, usize)> {
    let mut ordered: Vec<(usize, &(String, usize))> = counter.iter().enumerate().collect();
    ordered.sort_by(|a, b| b.1 .1.cmp(&a.1 .1).then(a.0.cmp(&b.0)));
    ordered.into_iter().take(limit).map(|(_, (k, v))| (k.clone(), *v)).collect()
}

pub fn weekly_audit_on(con: &Connection, days: i64) -> Result<Value> {
    let now = chrono::Utc::now();
    let cutoff = (now - chrono::Duration::days(days.max(1))).format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let total: i64 = con.query_row(
        "select count(*) from chunks where coalesce(created_at, '') >= ? and kind != 'delegation_outcome'",
        [&cutoff],
        |r| r.get(0),
    )?;
    let mut stmt = con.prepare(
        "select coalesce(tool_name, kind), count(*) as total, sum(case when status='failed' or kind='error' then 1 else 0 end) as fails
         from chunks where coalesce(created_at, '') >= ? and kind not in ('user_message', 'assistant_message', 'delegation_outcome')
         group by coalesce(tool_name, kind) having fails > 0 order by fails desc limit 12",
    )?;
    let failing = stmt
        .query_map([&cutoff], |r| Ok((opt_text(r.get_ref(0)?).unwrap_or_default(), r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let (mut chrome_total, mut chrome_missing, mut pkill, mut sleeps, mut py_import) = (0i64, 0i64, 0i64, 0i64, 0i64);
    let mut chrome_violators: Vec<(String, usize)> = Vec::new();
    let mut pkill_violators: Vec<(String, usize)> = Vec::new();
    let mut stmt = con.prepare(
        "select coalesce(model, '?'), status, substr(coalesce(text, ''), 1, 2000) from chunks
         where coalesce(created_at, '') >= ? and kind = 'command_execution'",
    )?;
    let mut rows = stmt.query([&cutoff])?;
    while let Some(r) = rows.next()? {
        let model = opt_text(r.get_ref(0)?).unwrap_or_default();
        let status = opt_text(r.get_ref(1)?).unwrap_or_default();
        let raw = opt_text(r.get_ref(2)?).unwrap_or_default();
        let input = raw.split("Output:").next().unwrap_or(&raw);
        let body = match input.split_once("Input:") {
            Some((_, rest)) => py_strip(rest),
            None => input,
        };
        if ["Google Chrome", "chrome-headless", "chromium"].iter().any(|t| body.contains(t))
            && ["--headless", "--screenshot", "--dump-dom", "playwright", "puppeteer"].iter().any(|t| body.contains(t))
            && !CHROME_INSTALL_RE.is_match(body)
        {
            chrome_total += 1;
            if !body.contains("use-mock-keychain") {
                chrome_missing += 1;
                bump(&mut chrome_violators, &model);
            }
        }
        if PKILL_RE.is_match(body) {
            pkill += 1;
            bump(&mut pkill_violators, &model);
        }
        if SLEEP_RE.is_match(body) {
            sleeps += 1;
        }
        if status == "failed" && (raw.contains("ModuleNotFoundError") || raw.contains("ImportError")) {
            py_import += 1;
        }
    }
    let (mut web_fetch, mut bg_wait, mut delegate) = (0i64, 0i64, 0i64);
    let mut signatures: Vec<(String, usize)> = Vec::new();
    let mut stmt = con.prepare(
        "select coalesce(tool_name, kind), substr(coalesce(text, ''), 1, 2000) from chunks
         where coalesce(created_at, '') >= ? and kind != 'delegation_outcome' and (kind = 'error' or status = 'failed')",
    )?;
    let mut rows = stmt.query([&cutoff])?;
    while let Some(r) = rows.next()? {
        let tool = opt_text(r.get_ref(0)?).unwrap_or_default();
        let raw = opt_text(r.get_ref(1)?).unwrap_or_default();
        if tool == "web_fetch" && raw.contains("context-mode") {
            web_fetch += 1;
        } else if tool == "mcp__t3-code__background_wait" {
            bg_wait += 1;
        } else if tool == "t3-code.delegate_task" || tool == "mcp__t3-code__delegate_task" {
            delegate += 1;
        }
        if !is_trivial_grep_exit1(&raw) {
            bump(&mut signatures, &normalize_error_signature(&raw));
        }
    }
    let mut alerts = Vec::new();
    if chrome_missing > 0 {
        alerts.push(format!("Chrome launched without --use-mock-keychain {chrome_missing}/{chrome_total} times"));
    }
    if pkill > 0 {
        alerts.push(format!("pkill/killall invoked {pkill} times (broad process kill)"));
    }
    if web_fetch > 0 {
        alerts.push(format!("web_fetch blocked by context-mode hook {web_fetch} times"));
    }
    if bg_wait >= 5 {
        alerts.push(format!("background_wait failed {bg_wait} times"));
    }
    if delegate >= 5 {
        alerts.push(format!("delegate_task failed {delegate} times"));
    }
    let analytics = model_analytics_on(con, days)?;
    let to_map = |items: Vec<(String, usize)>| -> Map<String, Value> { items.into_iter().map(|(k, v)| (k, json!(v))).collect() };
    Ok(json!({
        "generated_at": now.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        "window_days": days,
        "since": cutoff,
        "chunks_in_window": total,
        "compliance": {
            "chrome_launches": chrome_total,
            "chrome_missing_keychain_flag": chrome_missing,
            "chrome_violators": to_map(top_counts(&chrome_violators, 5)),
            "pkill_or_killall": pkill,
            "pkill_violators": to_map(top_counts(&pkill_violators, 5)),
            "shell_sleep_cmds": sleeps,
            "web_fetch_hook_blocks": web_fetch,
            "background_wait_failures": bg_wait,
            "delegate_task_failures": delegate,
            "python_import_failures": py_import,
        },
        "top_failing_tools": failing.into_iter().map(|(tool, total, fails)| json!({
            "tool": tool,
            "total": total,
            "failures": fails,
            "fail_pct": float_value(if total > 0 { round_to(100.0 * fails as f64 / total as f64, 1) } else { 0.0 }),
        })).collect::<Vec<_>>(),
        "top_error_signatures": top_counts(&signatures, 12).into_iter().map(|(sig, count)| json!({"signature": sig, "count": count})).collect::<Vec<_>>(),
        "models": analytics["models"],
        "alerts": alerts,
    }))
}

pub fn compute_weekly_audit(store: &MemoryStore, days: i64) -> Result<Value> {
    weekly_audit_on(&open_snapshot(store)?, days)
}

pub fn format_audit_markdown(audit: &Value) -> String {
    let c = &audit["compliance"];
    let s = |v: &Value| pyjson::py_str(v);
    let mut lines = vec![
        format!("# Tabularium Weekly Audit ({}, last {}d)", s(&audit["generated_at"]), s(&audit["window_days"])),
        String::new(),
        format!("- Chunks analyzed: `{}` (since `{}`)", s(&audit["chunks_in_window"]), s(&audit["since"])),
        format!("- Chrome without `--use-mock-keychain`: `{}/{}`", s(&c["chrome_missing_keychain_flag"]), s(&c["chrome_launches"])),
        format!("- `pkill`/`killall` invocations: `{}`", s(&c["pkill_or_killall"])),
        format!("- `web_fetch` hook blocks: `{}`", s(&c["web_fetch_hook_blocks"])),
        format!("- `background_wait` failures: `{}`", s(&c["background_wait_failures"])),
        format!("- `delegate_task` failures: `{}`", s(&c["delegate_task_failures"])),
        format!("- Shell `sleep` commands: `{}`", s(&c["shell_sleep_cmds"])),
        format!("- Python import failures: `{}`", s(&c["python_import_failures"])),
    ];
    if let Some(alerts) = audit["alerts"].as_array().filter(|a| !a.is_empty()) {
        lines.push("\n## Alerts".into());
        lines.extend(alerts.iter().map(|a| format!("- {}", s(a))));
    }
    if let Some(sigs) = audit["top_error_signatures"].as_array().filter(|a| !a.is_empty()) {
        lines.push("\n## Top Error Signatures".into());
        lines.extend(sigs.iter().take(8).map(|item| format!("- `{}x` {}", s(&item["count"]), s(&item["signature"]))));
    }
    lines.join("\n") + "\n"
}

