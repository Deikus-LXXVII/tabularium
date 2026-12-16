use crate::catalog::parse_iso_timestamp;
use crate::db::{self, opt_text};
use crate::experiments;
use crate::pyjson::{self, float_value, round_to};
use crate::check_evidence::{self, CheckIdentity};
use crate::stored_verdict::{StoredVerdict, VERDICT_COLUMNS};
use crate::resolution::{self, Classification, Evidence, Resolution, Step};
use crate::server::store::{build_fts_queries, register_functions, MemoryStore};
use crate::storage::now_secs;
use crate::text::{char_len, char_prefix, collapse_whitespace, compact_snippet, py_strip};
use anyhow::Result;
use regex::Regex;
use rusqlite::types::Value as SqlValue;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

const AUTO_PREFIXES: [&str; 14] = [
    "Delegated task ",
    "The following is a <SYSTEM_MESSAGE>",
    "[System",
    "[cron",
    "[timer",
    "Task id ",
    "Subagent ",
    "Scheduled task",
    "<task-notification>",
    "This session is being continued from a previous conversation",
    "Base directory for this skill:",
    "Use the ",
    "Review the ",
    "Independently review",
];

fn rx(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap_or_else(|err| panic!("invalid intelligence pattern: {err}"))
}

static OWNER_PUSHBACK_RE: LazyLock<Regex> = LazyLock::new(|| {
    rx(concat!(
        r"(?i)\b(не\s+спрашивай|не\s+трогай|не\s+надо|не\s+делай|не\s+удаляй|зачем\s+ты|почему\s+ты|",
        r"ты\s+забыл|я\s+же\s+говорил|я\s+просил|хватит|перестань|стоп|откати|верни|переделай|",
        r"имел\s+в\s*виду|простым\s+языком|сломал|не\s+так)\b"
    ))
});

pub(crate) static DECISION_RE: LazyLock<Regex> =
    LazyLock::new(|| rx(r"(?i)(^|\n)\s*1[\.\)]\s+|\b(утверждаю|подтверждаю|оставляй|удаляй|вливай|запускай|делай)\b"));

pub(crate) static OUTCOME_SIGNAL_RE: LazyLock<Regex> = LazyLock::new(|| {
    rx(r"(?i)(Verified:|###\s|Готово|Выложил|Исправлен|Развёрнут|Заверш|Сделано|Проверено|commit\s+[0-9a-f]{7}|\[main\s+[0-9a-f]{7})")
});

static ERROR_SIGNATURE_RE: LazyLock<Regex> = LazyLock::new(|| {
    rx(concat!(
        r"(?i)(Hook denied:[^\n]{0,90}|ModuleNotFoundError:[^\n]{0,80}|ImportError:[^\n]{0,80}|",
        r"SyntaxError:[^\n]{0,80}|AssertionError[^\n]{0,80}|TimeoutError[^\n]{0,80}|PermissionError[^\n]{0,80}|",
        r"FileNotFoundError[^\n]{0,80}|HTTP\s+[45]\d\d[^\n]{0,60}|Error\s+[45]\d\d[^\n]{0,60}|",
        r"RATE_LIMIT_EXCEEDED[^\n]{0,40}|oom-kill[^\n]{0,50}|error\[E\d+\]:[^\n]{0,80}|command not found[^\n]{0,60}|",
        r"No such file or directory[^\n]{0,60}|Usage limit reached|Provider error|FAILED\s+[^\n]{0,80}|Error:\s+[^\n]{0,90})"
    ))
});

static HEX_OR_NUM_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"\b[0-9a-f]{8,}\b"));

static FAILED_APPROACH_RE: LazyLock<Regex> = LazyLock::new(|| {
    rx(concat!(
        r"(?i)(didn'?t work|did not work|doesn'?t work|does not work|no longer works|failed to|still fail|",
        r"reverted|revert(ed|ing)? (the|this|that|it)|rolled back|roll(ed)? it back|rejected|abandon(ed)?|",
        r"dead end|ruled out|gave up|не сработал|не помогл|не работает|откатил|откатываю|отклон[её]н|",
        r"отказал(ся|ись) от|тупик|не взлетел)"
    ))
});

static SENTENCE_SPLIT_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"[.!?]+(?:\s+|$)|\n+"));

static CHROME_INSTALL_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"\b(playwright|brew|pip|npm)\s+install\b"));
static PKILL_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"(?:^|[;&|\n]\s*)(?:sudo\s+)?(pkill|killall)\s+"));
static SLEEP_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"(?:^|[;&|\n]\s*)sleep\s+\d"));

const SCHEMA_VERSION_KEY: &str = "intelligence_schema_version";
const SCHEMA_VERSION: &str = "3";
const MAX_SEQ_KEY: &str = "intelligence_max_seq";
const EVENTS_SEQ_KEY: &str = "intelligence_events_seq";
const PROGRESS_KEY: &str = "intelligence_progress";

const ERROR_FIX_RESOLUTION_COLUMNS: [(&str, &str); 7] = [
    ("resolution", "text not null default 'suggested'"),
    ("evidence", "text"),
    ("confidence", "text not null default 'low'"),
    ("source_ref", "text"),
    ("origin", "text not null default 'thread'"),
    ("verified_at", "text"),
    ("verified_seq", "int"),
];

pub const EXPERIMENT_FAILURE_BACKFILL_KEY: &str = "experiment_failures_backfill_v1";

pub fn ensure_intelligence_schema(con: &Connection) -> Result<()> {
    con.execute("create table if not exists meta(key text primary key, value text)", [])?;
    if db::get_meta(con, SCHEMA_VERSION_KEY)?.as_deref() != Some(SCHEMA_VERSION) {
        con.execute_batch("savepoint intelligence_schema")?;
        match migrate_intelligence_schema(con) {
            Ok(()) => con.execute_batch("release intelligence_schema")?,
            Err(err) => {
                let _ = con.execute_batch("rollback to intelligence_schema; release intelligence_schema");
                return Err(err);
            }
        }
    }
    ensure_category_column(con)?;
    backfill_experiment_failures(con)
}

fn ensure_category_column(con: &Connection) -> Result<()> {
    if !db::column_names(con, "error_fixes")?.iter().any(|column| column == "category") {
        con.execute("alter table error_fixes add column category text not null default 'code'", [])?;
    }
    Ok(())
}

fn backfill_experiment_failures(con: &Connection) -> Result<()> {
    if !db::table_exists(con, "chunks")? || db::get_meta(con, EXPERIMENT_FAILURE_BACKFILL_KEY)?.is_some() {
        return Ok(());
    }
    within_savepoint(con, "experiment_failures_backfill", || {
        index_experiment_failures(con, 0, i64::MAX)?;
        db::set_meta(con, EXPERIMENT_FAILURE_BACKFILL_KEY, &now_secs().to_string())
    })
}

fn migrate_intelligence_schema(con: &Connection) -> Result<()> {
    con.execute_batch(
        "create table if not exists thread_summaries(
            thread_id text primary key, project_title text, started_at text, updated_at text,
            max_seq int not null, turns int not null, models text, files_touched text, goal text,
            outcomes text, decisions text, errors_count int not null default 0, summary_text text not null
        );
        create index if not exists idx_tsum_project on thread_summaries(project_title, updated_at);
        create index if not exists idx_tsum_updated on thread_summaries(updated_at);
        create virtual table if not exists distilled_fts using fts5(
            thread_id unindexed, project_title, models, files_touched, summary_text, tokenize='unicode61'
        );
        create table if not exists error_fixes(
            fix_id integer primary key autoincrement, signature text not null, project_title text,
            thread_id text not null, error_seq int not null unique, fix_seq int, created_at text,
            tool_name text, error_snippet text not null, fix_summary text not null, files_changed text,
            resolution text not null default 'suggested', evidence text, confidence text not null default 'low',
            source_ref text, origin text not null default 'thread', verified_at text, verified_seq int,
            category text not null default 'code'
        );
        create virtual table if not exists error_fixes_fts using fts5(
            error_seq unindexed, signature, project_title, tool_name, error_snippet, fix_summary, files_changed,
            tokenize='unicode61'
        );
        create table if not exists error_events(
            seq integer primary key, thread_id text not null, project_title text not null,
            signature text not null, occurred_at text, check_key text
        );",
    )?;
    if !db::column_names(con, "thread_summaries")?.iter().any(|column| column == "failed_approaches") {
        con.execute("alter table thread_summaries add column failed_approaches text", [])?;
    }
    let existing = db::column_names(con, "error_fixes")?;
    let origin_was_missing = !existing.iter().any(|column| column == "origin");
    for (name, definition) in ERROR_FIX_RESOLUTION_COLUMNS.iter().filter(|(name, _)| !existing.iter().any(|column| column == name)) {
        con.execute(&format!("alter table error_fixes add column {name} {definition}"), [])?;
    }
    if origin_was_missing {
        con.execute("update error_fixes set origin = 'experiment' where tool_name = 'fornax'", [])?;
    }
    con.execute("update error_fixes set source_ref = thread_id || '@' || error_seq where source_ref is null", [])?;
    con.execute_batch(
        "create index if not exists idx_efix_sig on error_fixes(signature);
         create index if not exists idx_efix_created on error_fixes(created_at);
         create index if not exists idx_efix_thread_origin on error_fixes(thread_id, origin);
         create index if not exists idx_efix_resolution on error_fixes(resolution, created_at);
         create index if not exists idx_error_events_signature on error_events(signature, occurred_at);",
    )?;
    rebuild_error_fix_index(con)?;
    con.execute("delete from error_events", [])?;
    forget_intelligence_progress(con)?;
    db::set_meta(con, SCHEMA_VERSION_KEY, SCHEMA_VERSION)
}

fn rebuild_error_fix_index(con: &Connection) -> Result<()> {
    con.execute("delete from error_fixes_fts", [])?;
    let mut stmt = con.prepare(
        "select fix_id, error_seq, signature, coalesce(project_title, ''), coalesce(tool_name, ''), error_snippet, fix_summary,
                coalesce(files_changed, '') from error_fixes",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, String>(7)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);
    for (fix_id, error_seq, signature, project, tool, snippet, summary, files_json) in rows {
        let files = parse_paths(&files_json).join(" ");
        con.execute(
            "insert into error_fixes_fts(rowid, error_seq, signature, project_title, tool_name, error_snippet, fix_summary, files_changed)
             values(?,?,?,?,?,?,?,?)",
            params![fix_id, error_seq, signature, project, tool, snippet, summary, files],
        )?;
    }
    Ok(())
}

pub fn forget_intelligence_progress(con: &Connection) -> Result<()> {
    con.execute("delete from meta where key in (?, ?, ?)", params![MAX_SEQ_KEY, EVENTS_SEQ_KEY, PROGRESS_KEY])?;
    Ok(())
}

fn source_ref(thread_id: &str, error_seq: i64) -> String {
    format!("{thread_id}@{error_seq}")
}

pub fn is_human_prompt(text: &str, thread_id: &str) -> bool {
    let stripped = py_strip(text);
    if stripped.is_empty() || thread_id.starts_with("thread:delegated-task:") {
        return false;
    }
    !AUTO_PREFIXES.iter().any(|prefix| stripped.starts_with(prefix))
}

fn truncate_chars(text: &str, limit: usize) -> String {
    char_prefix(text, limit).to_string()
}

pub fn normalize_error_signature(text: &str) -> String {
    if let Some(found) = ERROR_SIGNATURE_RE.captures(text).and_then(|c| c.get(1)) {
        let raw = collapse_whitespace(py_strip(found.as_str()));
        return truncate_chars(&HEX_OR_NUM_RE.replace_all(&raw, "<ID>"), 120);
    }
    let lines: Vec<&str> = text.lines().map(py_strip).filter(|l| !l.is_empty()).collect();
    for line in lines.iter().rev() {
        let lower = line.to_lowercase();
        if ["error", "fail", "exception", "denied", "exit code", "traceback"].iter().any(|t| lower.contains(t)) {
            return truncate_chars(&HEX_OR_NUM_RE.replace_all(line, "<ID>"), 120);
        }
    }
    match lines.first() {
        Some(first) => truncate_chars(&HEX_OR_NUM_RE.replace_all(first, "<ID>"), 120),
        None => "unknown_error".to_string(),
    }
}

pub fn is_trivial_grep_exit1(text: &str) -> bool {
    if !text.contains("Exit code 1") && !text.contains("exited with code 1") {
        return false;
    }
    let input = text.split("Output:").next().unwrap_or(text);
    let tail = text.rsplit("Output:").next().unwrap_or(text);
    ["grep ", "rg ", "diff ", "test -"].iter().any(|t| input.contains(t)) && !char_prefix(tail, 200).contains("Error")
}

pub fn extract_failed_approaches(texts: &[&str], limit: usize) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    for text in texts {
        let head = char_prefix(text, 6000);
        for sentence in SENTENCE_SPLIT_RE.split(head) {
            let trimmed = py_strip(sentence);
            if char_len(trimmed) < 12 || !FAILED_APPROACH_RE.is_match(trimmed) {
                continue;
            }
            let snippet = compact_snippet(trimmed, 160);
            if seen.insert(snippet.to_lowercase()) {
                found.push(snippet);
            }
        }
    }
    let skip = found.len().saturating_sub(limit);
    found.into_iter().skip(skip).collect()
}

fn fix_hint_from_text(text: &str) -> String {
    text.lines()
        .map(py_strip)
        .filter(|line| ["Diagnosis:", "Hint:", "Fix:", "Efficiency:"].iter().any(|p| line.starts_with(p)))
        .collect::<Vec<_>>()
        .join(" | ")
}

struct ChunkRow {
    seq: i64,
    kind: String,
    project_title: String,
    model: String,
    tool_name: String,
    status: String,
    file_paths: String,
    created_at: String,
    workspace_root: String,
    text: String,
    verdict: StoredVerdict,
}

fn parse_paths(raw: &str) -> Vec<String> {
    match pyjson::parse(raw) {
        Some(Value::Array(items)) => items.iter().filter(|v| pyjson::truthy(v)).map(pyjson::py_str).collect(),
        _ => Vec::new(),
    }
}

fn most_common(counter: &[(String, usize)], limit: usize) -> Vec<String> {
    let mut ordered: Vec<(usize, &(String, usize))> = counter.iter().enumerate().collect();
    ordered.sort_by(|a, b| b.1 .1.cmp(&a.1 .1).then(a.0.cmp(&b.0)));
    ordered.into_iter().take(limit).map(|(_, (name, _))| name.clone()).collect()
}

fn bump(counter: &mut Vec<(String, usize)>, key: &str) {
    match counter.iter_mut().find(|(k, _)| k == key) {
        Some(entry) => entry.1 += 1,
        None => counter.push((key.to_string(), 1)),
    }
}

struct FixRow {
    signature: String,
    project_title: String,
    thread_id: String,
    error_seq: i64,
    fix_seq: Option<i64>,
    created_at: String,
    tool_name: String,
    error_snippet: String,
    fix_summary: String,
    files: Vec<String>,
    resolution: Resolution,
    evidence: Evidence,
    verified_at: Option<String>,
    verified_seq: Option<i64>,
    origin: &'static str,
    category: &'static str,
}

fn insert_fix(con: &Connection, fix: &FixRow) -> Result<bool> {
    let files_json = pyjson::spaced(&json!(fix.files));
    let inserted = con.execute(
        "insert or ignore into error_fixes(signature, project_title, thread_id, error_seq, fix_seq, created_at,
            tool_name, error_snippet, fix_summary, files_changed, resolution, evidence, confidence, source_ref, origin,
            verified_at, verified_seq, category) values(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        params![
            fix.signature,
            fix.project_title,
            fix.thread_id,
            fix.error_seq,
            fix.fix_seq,
            fix.created_at,
            fix.tool_name,
            fix.error_snippet,
            fix.fix_summary,
            files_json,
            fix.resolution.as_str(),
            pyjson::compact(&fix.evidence.to_json()),
            fix.evidence.confidence(fix.resolution).as_str(),
            source_ref(&fix.thread_id, fix.error_seq),
            fix.origin,
            fix.verified_at,
            fix.verified_seq,
            fix.category,
        ],
    )?;
    if inserted > 0 {
        let fix_id = con.last_insert_rowid();
        con.execute(
            "insert into error_fixes_fts(rowid, error_seq, signature, project_title, tool_name, error_snippet, fix_summary, files_changed)
             values(?,?,?,?,?,?,?,?)",
            params![fix_id, fix.error_seq, fix.signature, fix.project_title, fix.tool_name, fix.error_snippet, fix.fix_summary, fix.files.join(" ")],
        )?;
    }
    Ok(inserted > 0)
}

fn load_thread_rows(con: &Connection, thread_id: &str) -> Result<Vec<ChunkRow>> {
    let mut stmt = con.prepare(&format!(
        "select seq, kind, project_title, model, tool_name, status, file_paths, created_at, workspace_root, text, {}
         from chunks where thread_id = ? and kind != 'delegation_outcome' order by created_at, seq",
        VERDICT_COLUMNS.join(", ")
    ))?;
    let rows = stmt.query_map([thread_id], |r| {
        let text = |i: usize| -> rusqlite::Result<String> { Ok(opt_text(r.get_ref(i)?).unwrap_or_default()) };
        Ok(ChunkRow {
            seq: r.get(0)?,
            kind: text(1)?,
            project_title: text(2)?,
            model: text(3)?,
            tool_name: text(4)?,
            status: text(5)?,
            file_paths: text(6)?,
            created_at: text(7)?,
            workspace_root: text(8)?,
            text: text(9)?,
            verdict: StoredVerdict::from_row(r, 10)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

struct DistillOutcome {
    new_fixes: usize,
    signatures: Vec<String>,
}

fn distill_thread(con: &Connection, tid: &str, rows: &[ChunkRow]) -> Result<DistillOutcome> {
    let project_title = rows.iter().rev().find(|r| !r.project_title.is_empty()).map(|r| r.project_title.clone()).unwrap_or_default();
    let started_at = rows.iter().find(|r| !r.created_at.is_empty()).map(|r| r.created_at.clone()).unwrap_or_default();
    let updated_at = rows.iter().rev().find(|r| !r.created_at.is_empty()).map(|r| r.created_at.clone()).unwrap_or_default();
    let max_seq = rows.iter().map(|r| r.seq).max().unwrap_or(0);
    let mut models: Vec<String> = Vec::new();
    let mut files: Vec<(String, usize)> = Vec::new();
    let mut user_msgs: Vec<&str> = Vec::new();
    let mut asst_msgs: Vec<&str> = Vec::new();
    let mut errors_count = 0;
    for row in rows {
        if !row.model.is_empty() && !models.contains(&row.model) {
            models.push(row.model.clone());
        }
        if !row.file_paths.is_empty() {
            for path in parse_paths(&row.file_paths) {
                bump(&mut files, &path);
            }
        }
        match row.kind.as_str() {
            "user_message" => user_msgs.push(&row.text),
            "assistant_message" => asst_msgs.push(&row.text),
            _ => {}
        }
        if row.status == "failed" || row.kind == "error" {
            errors_count += 1;
        }
    }
    let turns = user_msgs.len() + asst_msgs.len();
    let human: Vec<&str> = user_msgs.iter().copied().filter(|t| is_human_prompt(t, tid)).collect();
    let goal_source = human.first().copied().or(user_msgs.first().copied()).unwrap_or("");
    let goal = compact_snippet(goal_source, 360);
    let decision_lines: Vec<String> =
        human.iter().skip(1).filter(|t| DECISION_RE.is_match(t)).map(|t| compact_snippet(t, 220)).collect();
    let decisions = decision_lines[decision_lines.len().saturating_sub(4)..].join(" | ");
    let signal: Vec<String> =
        asst_msgs.iter().filter(|t| OUTCOME_SIGNAL_RE.is_match(t)).map(|t| compact_snippet(t, 380)).collect();
    let outcomes = if !signal.is_empty() {
        signal[signal.len().saturating_sub(3)..].join(" || ")
    } else {
        asst_msgs[asst_msgs.len().saturating_sub(2)..].iter().map(|t| compact_snippet(t, 360)).collect::<Vec<_>>().join(" || ")
    };
    let mut approach_sources: Vec<&str> = asst_msgs.clone();
    approach_sources.extend(human.iter().skip(1));
    let failed = extract_failed_approaches(&approach_sources, 3);
    let top_files = most_common(&files, 15);
    let mut summary_parts = Vec::new();
    if !goal.is_empty() {
        summary_parts.push(format!("Goal: {goal}"));
    }
    if !decisions.is_empty() {
        summary_parts.push(format!("Decisions: {decisions}"));
    }
    if !outcomes.is_empty() {
        summary_parts.push(format!("Outcomes: {outcomes}"));
    }
    if !failed.is_empty() {
        summary_parts.push(format!("Failed approaches: {}", failed.join(" | ")));
    }
    let summary_text = if summary_parts.is_empty() { format!("Thread {tid} ({turns} turns)") } else { summary_parts.join("\n") };

    let timeline: Vec<TimelineEntry> = rows.iter().map(timeline_entry).collect();
    let error_signatures: Vec<Option<String>> = rows.iter().map(error_signature_of).collect();
    let mut fixes = Vec::new();
    for (idx, row) in rows.iter().enumerate() {
        let Some(signature) = &error_signatures[idx] else { continue };
        let window_end = error_signatures[idx + 1..]
            .iter()
            .position(|later| later.as_ref() == Some(signature))
            .map_or(rows.len(), |offset| idx + 1 + offset);
        let mut changed: Vec<String> = Vec::new();
        let mut fix_summary = String::new();
        let mut fix_seq = None;
        for forward in rows[idx + 1..window_end].iter().take(25) {
            if forward.kind == "file_change" && !forward.file_paths.is_empty() {
                for path in parse_paths(&forward.file_paths) {
                    if !changed.contains(&path) {
                        changed.push(path);
                    }
                }
            } else if forward.kind == "assistant_message" && char_len(py_strip(&forward.text)) >= 60 {
                fix_summary = compact_snippet(&forward.text, 500);
                fix_seq = Some(forward.seq);
                break;
            }
        }
        if fix_summary.is_empty() && changed.is_empty() {
            continue;
        }
        if fix_summary.is_empty() {
            fix_summary = format!("Modified files: {}", changed.iter().take(5).cloned().collect::<Vec<_>>().join(", "));
        }
        let target = failed_check_identity(row);
        let steps: Vec<Step> = timeline[idx + 1..window_end].iter().filter_map(TimelineEntry::as_step).collect();
        let Classification { resolution, evidence, verified_at, verified_seq } = resolution::classify(target.as_ref(), &steps);
        fixes.push(FixRow {
            signature: signature.clone(),
            project_title: project_title.clone(),
            thread_id: tid.to_string(),
            error_seq: row.seq,
            fix_seq,
            created_at: row.created_at.clone(),
            tool_name: if row.tool_name.is_empty() { row.kind.clone() } else { row.tool_name.clone() },
            error_snippet: compact_snippet(&row.text, 420),
            fix_summary,
            files: changed.into_iter().take(10).collect(),
            resolution,
            evidence,
            verified_at: verified_at.as_deref().and_then(sortable_timestamp),
            verified_seq,
            origin: ORIGIN_THREAD,
            category: experiments::CATEGORY_CODE,
        });
    }
    con.execute_batch("savepoint distill_thread")?;
    let written = (|| -> Result<DistillOutcome> {
        con.execute(
            "insert or replace into thread_summaries(thread_id, project_title, started_at, updated_at, max_seq, turns,
                models, files_touched, goal, outcomes, decisions, errors_count, summary_text, failed_approaches)
             values(?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
            params![
                tid,
                project_title,
                started_at,
                updated_at,
                max_seq,
                turns as i64,
                pyjson::spaced(&json!(models)),
                pyjson::spaced(&json!(top_files)),
                goal,
                outcomes,
                decisions,
                errors_count,
                summary_text,
                pyjson::spaced(&json!(failed)),
            ],
        )?;
        con.execute("delete from distilled_fts where thread_id = ?", [tid])?;
        con.execute(
            "insert into distilled_fts(thread_id, project_title, models, files_touched, summary_text) values(?,?,?,?,?)",
            params![tid, project_title, models.join(" "), top_files.join(" "), summary_text],
        )?;
        let previous = delete_thread_error_fixes(con, tid)?;
        let mut new_fixes = 0;
        let mut signatures = Vec::new();
        for fix in &fixes {
            if insert_fix(con, fix)? {
                signatures.push(fix.signature.clone());
                if !previous.error_seqs.contains(&fix.error_seq) {
                    new_fixes += 1;
                }
            }
        }
        Ok(DistillOutcome { new_fixes, signatures })
    })();
    match written {
        Ok(outcome) => {
            con.execute_batch("release distill_thread")?;
            Ok(outcome)
        }
        Err(err) => {
            let _ = con.execute_batch("rollback to distill_thread; release distill_thread");
            Err(err)
        }
    }
}

const ORIGIN_THREAD: &str = "thread";
const ORIGIN_EXPERIMENT: &str = "experiment";

fn error_signature_of(row: &ChunkRow) -> Option<String> {
    let is_error = row.kind == "error" || (row.kind == "command_execution" && row.status == "failed");
    if !is_error || (row.kind == "command_execution" && is_trivial_grep_exit1(&row.text)) {
        return None;
    }
    Some(normalize_error_signature(&row.text))
}

fn failed_check_identity(row: &ChunkRow) -> Option<CheckIdentity> {
    if row.kind != "command_execution" {
        return None;
    }
    stored_or_text_identity(&row.verdict, &row.status, &row.text, &row.workspace_root)
}

fn stored_or_text_identity(verdict: &StoredVerdict, status: &str, text: &str, workspace_root: &str) -> Option<CheckIdentity> {
    match verdict.current_judgment(status) {
        Some(judgment) => judgment.identity,
        None => check_evidence::parse_command_chunk(text).and_then(|chunk| check_evidence::identify(&chunk.command, workspace_root)),
    }
}

enum TimelineEntry<'a> {
    Edit { paths: Vec<String>, diff: &'a str },
    Command { command: String, output: String, row: &'a ChunkRow },
    Other,
}

impl TimelineEntry<'_> {
    fn as_step(&self) -> Option<Step<'_>> {
        match self {
            TimelineEntry::Edit { paths, diff } => Some(Step::Edit { paths, diff }),
            TimelineEntry::Command { command, output, row } => Some(Step::Command {
                command,
                status: &row.status,
                output,
                chunk_text: Cow::Borrowed(&row.text),
                workspace_root: &row.workspace_root,
                at: &row.created_at,
                seq: row.seq,
                stored: &row.verdict,
            }),
            TimelineEntry::Other => None,
        }
    }
}

fn timeline_entry(row: &ChunkRow) -> TimelineEntry<'_> {
    match row.kind.as_str() {
        "file_change" if row.status == "completed" => {
            let paths = parse_paths(&row.file_paths);
            if paths.is_empty() {
                TimelineEntry::Other
            } else {
                TimelineEntry::Edit { paths, diff: &row.text }
            }
        }
        "command_execution" => {
            let (command, output) = check_evidence::parse_command_chunk(&row.text).map(|chunk| (chunk.command, chunk.output)).unwrap_or_default();
            TimelineEntry::Command { command, output, row }
        }
        _ => TimelineEntry::Other,
    }
}

#[derive(Default)]
struct RemovedFixes {
    error_seqs: HashSet<i64>,
    signatures: Vec<String>,
}

fn remove_fixes(con: &Connection, select_sql: &str, key: impl rusqlite::Params) -> Result<RemovedFixes> {
    let mut stmt = con.prepare(select_sql)?;
    let found = stmt
        .query_map(key, |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);
    let mut removed = RemovedFixes::default();
    for (fix_id, error_seq, signature) in found {
        con.execute("delete from error_fixes_fts where rowid = ?", [fix_id])?;
        con.execute("delete from error_fixes where fix_id = ?", [fix_id])?;
        removed.error_seqs.insert(error_seq);
        removed.signatures.push(signature);
    }
    Ok(removed)
}

fn delete_thread_error_fixes(con: &Connection, thread_id: &str) -> Result<RemovedFixes> {
    remove_fixes(
        con,
        "select fix_id, error_seq, signature from error_fixes where thread_id = ?1 and origin = ?2",
        params![thread_id, ORIGIN_THREAD],
    )
}

fn purge_thread_derivations(con: &Connection, thread_id: &str) -> Result<()> {
    delete_thread_error_fixes(con, thread_id)?;
    con.execute("delete from thread_summaries where thread_id = ?", [thread_id])?;
    con.execute("delete from distilled_fts where thread_id = ?", [thread_id])?;
    Ok(())
}

pub fn purge_experiment_error_fixes(con: &Connection, error_seqs: &[i64]) -> Result<()> {
    for seq in error_seqs {
        remove_fixes(
            con,
            "select fix_id, error_seq, signature from error_fixes where error_seq = ?1 and origin = ?2",
            params![seq, ORIGIN_EXPERIMENT],
        )?;
    }
    Ok(())
}

pub struct DeletedChunk {
    pub seq: i64,
    pub thread_id: String,
}

pub fn forget_replaced_chunk(con: &Connection, replaced_seq: i64) -> Result<()> {
    purge_experiment_error_fixes(con, &[replaced_seq])?;
    let signatures = forget_error_events(con, &[replaced_seq])?;
    reevaluate_signatures(con, &signatures)?;
    Ok(())
}

pub fn reconcile_deleted_chunks(con: &Connection, deleted: &[DeletedChunk]) -> Result<()> {
    if deleted.is_empty() {
        return Ok(());
    }
    ensure_intelligence_schema(con)?;
    let seqs: Vec<i64> = deleted.iter().map(|chunk| chunk.seq).collect();
    purge_experiment_error_fixes(con, &seqs)?;
    let mut signatures = forget_error_events(con, &seqs)?;
    let mut threads: Vec<&str> = deleted.iter().map(|chunk| chunk.thread_id.as_str()).filter(|id| !id.is_empty()).collect();
    threads.sort_unstable();
    threads.dedup();
    for thread_id in threads {
        let rows = load_thread_rows(con, thread_id)?;
        if rows.is_empty() {
            purge_thread_derivations(con, thread_id)?;
        } else {
            signatures.extend(distill_thread(con, thread_id, &rows)?.signatures);
        }
    }
    reevaluate_signatures(con, &signatures)?;
    Ok(())
}

const EVENT_SEQ_WINDOW: i64 = 20_000;
const SIGNATURE_WORD_MINIMUM: usize = 2;
const GENERIC_SIGNATURE_WORDS: [&str; 44] = [
    "error", "errors", "failed", "fail", "failure", "exception", "traceback", "exit", "code", "command", "found", "such", "file",
    "directory", "permission", "denied", "timeout", "timed", "test", "tests", "assertion", "assertionerror", "syntaxerror",
    "importerror", "filenotfounderror", "permissionerror", "timeouterror", "http", "usage", "limit", "reached", "provider",
    "unknown", "the", "and", "for", "not", "was", "with", "from", "this", "that", "has", "are",
];

pub fn sortable_timestamp(raw: &str) -> Option<String> {
    static SECOND_PRECISION_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}"));
    SECOND_PRECISION_RE.find(raw.trim()).map(|found| found.as_str().to_string())
}

pub fn is_specific_signature(signature: &str) -> bool {
    signature
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| char_len(word) >= 3 && *word != "ID")
        .filter(|word| !GENERIC_SIGNATURE_WORDS.contains(&word.to_lowercase().as_str()))
        .count()
        >= SIGNATURE_WORD_MINIMUM
}

fn forget_error_events(con: &Connection, seqs: &[i64]) -> Result<Vec<String>> {
    let mut signatures = Vec::new();
    for batch in seqs.chunks(500) {
        let placeholders = vec!["?"; batch.len()].join(",");
        let mut stmt = con.prepare(&format!("select signature from error_events where seq in ({placeholders})"))?;
        let found = stmt.query_map(params_from_iter(batch.iter()), |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);
        signatures.extend(found);
        con.execute(&format!("delete from error_events where seq in ({placeholders})"), params_from_iter(batch.iter()))?;
    }
    Ok(signatures)
}

fn index_error_events(con: &Connection, after_seq: i64, through_seq: i64) -> Result<Vec<String>> {
    let mut stmt = con.prepare(&format!(
        "select seq, coalesce(thread_id, ''), coalesce(project_title, ''), coalesce(created_at, ''), kind,
                coalesce(workspace_root, ''), text, coalesce(status, ''), {}
         from chunks
         where seq > ?1 and seq <= ?2 and (kind = 'error' or (kind = 'command_execution' and status = 'failed'))
         order by seq",
        VERDICT_COLUMNS.join(", ")
    ))?;
    let rows = stmt
        .query_map([after_seq, through_seq], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                opt_text(r.get_ref(6)?).unwrap_or_default(),
                r.get::<_, String>(7)?,
                StoredVerdict::from_row(r, 8)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);
    let mut signatures = Vec::new();
    for (seq, thread_id, project_title, created_at, kind, workspace_root, text, status, verdict) in rows {
        if kind == "command_execution" && is_trivial_grep_exit1(&text) {
            continue;
        }
        let signature = normalize_error_signature(&text);
        let check_key = if kind == "command_execution" {
            stored_or_text_identity(&verdict, &status, &text, &workspace_root).map(|identity| identity.key())
        } else {
            None
        };
        con.execute(
            "insert or replace into error_events(seq, thread_id, project_title, signature, occurred_at, check_key) values(?,?,?,?,?,?)",
            params![seq, thread_id, project_title, signature, sortable_timestamp(&created_at), check_key],
        )?;
        signatures.push(signature);
    }
    Ok(signatures)
}

pub fn reevaluate_signatures(con: &Connection, signatures: &[String]) -> Result<usize> {
    let unique: HashSet<&String> = signatures.iter().collect();
    let mut changed = 0;
    for signature in unique {
        let specific = is_specific_signature(signature);
        type Candidate = (i64, String, String, String, Option<i64>, Option<String>, String);
        let candidates: Vec<Candidate> = {
            let mut stmt = con.prepare(
                "select fix_id, thread_id, coalesce(project_title, ''), verified_at, verified_seq, evidence, resolution
                 from error_fixes
                 where signature = ? and verified_at is not null and verified_at != '' and resolution in ('verified', 'regressed')",
            )?;
            let found = stmt
                .query_map([signature], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            found
        };
        for (fix_id, thread_id, project, verified_at, verified_seq, evidence_json, stored) in candidates {
            let mut evidence = evidence_json.as_deref().and_then(pyjson::parse).map(|v| Evidence::from_json(&v)).unwrap_or_default();
            let recurred = specific && error_recurred_after(con, signature, &thread_id, &project, &verified_at, verified_seq, evidence.check_key())?;
            evidence.error_recurred = recurred;
            let resolved = if recurred { Resolution::Verified.advance(resolution::Event::ErrorReappeared) } else { Resolution::Verified };
            let refreshed_json = pyjson::compact(&evidence.to_json());
            if resolved.as_str() == stored && evidence_json.as_deref() == Some(refreshed_json.as_str()) {
                continue;
            }
            con.execute(
                "update error_fixes set resolution = ?, evidence = ?, confidence = ? where fix_id = ?",
                params![resolved.as_str(), refreshed_json, evidence.confidence(resolved).as_str(), fix_id],
            )?;
            changed += 1;
        }
    }
    Ok(changed)
}

fn error_recurred_after(
    con: &Connection,
    signature: &str,
    thread_id: &str,
    project: &str,
    verified_at: &str,
    verified_seq: Option<i64>,
    check_key: Option<String>,
) -> Result<bool> {
    let found = con
        .query_row(
            "select 1 from error_events e
             where e.signature = ?1 and e.occurred_at is not null
               and (e.occurred_at > ?2 or (e.occurred_at = ?2 and ?3 is not null and e.seq > ?3))
               and (e.thread_id = ?4 or (?5 != '' and ?6 is not null and e.project_title = ?5 and e.check_key = ?6))
             limit 1",
            params![signature, verified_at, verified_seq, thread_id, project, check_key],
            |_| Ok(()),
        )
        .optional()?;
    Ok(found.is_some())
}

fn index_experiment_failures(con: &Connection, after_seq: i64, through_seq: i64) -> Result<usize> {
    let mut stmt = con.prepare(
        "select seq, coalesce(thread_id, ''), coalesce(project_title, ''), coalesce(created_at, ''), chunk_id, text, file_paths, status
         from chunks where seq > ? and seq <= ? and kind = 'colab_experiment' and status in ('failed', 'session_lost')",
    )?;
    let rows = stmt
        .query_map([after_seq, through_seq], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                opt_text(r.get_ref(6)?).unwrap_or_default(),
                r.get::<_, String>(7)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut added = 0;
    for (seq, thread_id, project, created, chunk_id, text, paths, status) in rows {
        let category = experiments::category_for_status(&status);
        let mut hint = fix_hint_from_text(&text);
        let signature = if category == experiments::CATEGORY_INFRASTRUCTURE {
            hint = experiments::INFRASTRUCTURE_FIX_HINT.to_string();
            experiments::SESSION_LOST_STATUS.to_string()
        } else {
            normalize_error_signature(&text)
        };
        if hint.is_empty() {
            continue;
        }
        let fix = FixRow {
            signature,
            project_title: project,
            thread_id: if thread_id.is_empty() { chunk_id } else { thread_id },
            error_seq: seq,
            fix_seq: None,
            created_at: created,
            tool_name: "fornax".into(),
            error_snippet: compact_snippet(&text, 420),
            fix_summary: compact_snippet(&hint, 500),
            files: parse_paths(&paths),
            resolution: Resolution::Suggested,
            evidence: Evidence::default(),
            verified_at: None,
            verified_seq: None,
            origin: ORIGIN_EXPERIMENT,
            category,
        };
        if insert_fix(con, &fix)? {
            added += 1;
        }
    }
    Ok(added)
}

fn within_savepoint<T>(con: &Connection, name: &str, work: impl FnOnce() -> Result<T>) -> Result<T> {
    con.execute_batch(&format!("savepoint {name}"))?;
    match work() {
        Ok(value) => {
            con.execute_batch(&format!("release {name}"))?;
            Ok(value)
        }
        Err(err) => {
            let _ = con.execute_batch(&format!("rollback to {name}; release {name}"));
            Err(err)
        }
    }
}

fn meta_i64(con: &Connection, key: &str) -> Result<i64> {
    Ok(db::get_meta(con, key)?.and_then(|value| value.parse().ok()).unwrap_or(0))
}

struct RefreshPlan {
    watermark: i64,
    target: i64,
    latest: i64,
    threads: Vec<String>,
}

fn plan_refresh(store: &MemoryStore) -> Result<Option<RefreshPlan>> {
    let inner = store.lock();
    let con = &inner.con;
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
        let inner = store.lock();
        let con = &inner.con;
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
        let watermark = meta_i64(&store.lock().con, MAX_SEQ_KEY)?;
        return Ok(json!({"updated_threads": 0, "new_error_fixes": 0, "watermark": watermark}));
    };
    let mut updated = 0;
    let mut new_fixes = 0;
    if plan.target > plan.watermark {
        for tid in &plan.threads {
            let inner = store.lock();
            let con = &inner.con;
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
        let inner = store.lock();
        let con = &inner.con;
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
    let inner = store.lock();
    let con = &inner.con;
    ensure_intelligence_schema(con)?;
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
        let inner = store.lock();
        ensure_intelligence_schema(&inner.con)?;
        let mut stmt = inner.con.prepare(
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
    let inner = store.lock();
    let con = &inner.con;
    ensure_intelligence_schema(con)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_approaches_capture_reverted_attempts() {
        let texts = [
            "I tried raising the zstd level to 19 but it didn't work because packing became too slow. Switched to level 3.",
            "Откатил изменения в mirror.rs, подход с mmap не сработал на внешнем диске.",
            "Everything passes now.",
        ];
        let found = extract_failed_approaches(&texts, 3);
        assert_eq!(found.len(), 2);
        assert!(found[0].contains("didn't work"));
        assert!(found[1].contains("Откатил"));
    }

    #[test]
    fn error_signature_normalizes_ids() {
        assert_eq!(normalize_error_signature("boom\nHTTP 429 Too Many Requests for deadbeef1234"), "HTTP 429 Too Many Requests for <ID>");
        assert_eq!(normalize_error_signature(""), "unknown_error");
    }
}
