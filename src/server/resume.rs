use crate::compact::{self, CapPolicy, DropEnd};
use crate::db::{self, opt_text};
use crate::pyjson;
use crate::server::checks::{self, CheckOutcome};
use crate::server::intelligence::{self, DECISION_RE, OUTCOME_SIGNAL_RE};
use crate::server::store::{self, MemoryStore};
use crate::text::{char_len, compact_snippet, py_strip};
use anyhow::Result;
use regex::Regex;
use rusqlite::types::Value as SqlValue;
use rusqlite::{params_from_iter, Connection};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::LazyLock;

pub const DEFAULT_WINDOW_HOURS: i64 = 48;
pub const DEFAULT_ITEM_LIMIT: usize = 10;
pub const MAX_ITEM_LIMIT: usize = 50;
pub const DEFAULT_MAX_BYTES: usize = 6000;
pub const MIN_MAX_BYTES: usize = 600;
pub const MAX_MAX_BYTES: usize = 32000;

pub const MAX_SCANNED_ROWS: usize = 20_000;
const CHECK_LOOKAHEAD_ROWS: usize = 25;
const MAX_CHANGED_FILES: usize = 15;
const MAX_THREADS: usize = 8;
const ITEM_SNIPPET_CHARS: usize = 240;
const TITLE_SNIPPET_CHARS: usize = 100;

fn rx(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap_or_else(|err| panic!("invalid resume pattern: {err}"))
}

static SENTENCE_SPLIT_RE: LazyLock<Regex> = LazyLock::new(|| rx(r"[.!?]+(?:\s+|$)|\n+"));

static AGENT_OPEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    rx(concat!(
        r"(?i)\b(next steps?|todo|follow-?ups?|still need(s|ed)?|left to do|not yet|will do next|",
        r"осталось|следующий шаг|не успел\w*)\b"
    ))
});

static OWNER_OPEN_RE: LazyLock<Regex> =
    LazyLock::new(|| rx(r"(?i)\b(не\s+забудь|на\s+потом|в\s+следующий\s+раз|позже\s+сделаем|todo|don'?t\s+forget|later)\b"));

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Category {
    Decision,
    Completed,
    Open,
    FailedApproach,
}

impl Category {
    pub const ALL: [Category; 4] = [Category::Decision, Category::Completed, Category::Open, Category::FailedApproach];

    pub fn key(self) -> &'static str {
        match self {
            Category::Decision => "decisions",
            Category::Completed => "completed",
            Category::Open => "open",
            Category::FailedApproach => "failed_approaches",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Evidence {
    OwnerStated,
    AgentReported,
    VerifiedByCheck,
}

impl Evidence {
    pub fn as_str(self) -> &'static str {
        match self {
            Evidence::OwnerStated => "owner_stated",
            Evidence::AgentReported => "agent_reported",
            Evidence::VerifiedByCheck => "verified_by_check",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Item {
    pub category: Category,
    pub text: String,
    pub seq: i64,
    pub thread_id: String,
    pub ts: String,
    pub evidence: Evidence,
}

impl Item {
    fn to_json(&self) -> Value {
        json!({
            "text": self.text,
            "seq": self.seq,
            "thread_id": self.thread_id,
            "ts": self.ts,
            "evidence": self.evidence.as_str(),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RowKind {
    UserMessage,
    AssistantMessage,
    CommandExecution,
    FileChange,
}

impl RowKind {
    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "user_message" => Some(Self::UserMessage),
            "assistant_message" => Some(Self::AssistantMessage),
            "command_execution" => Some(Self::CommandExecution),
            "file_change" => Some(Self::FileChange),
            _ => None,
        }
    }
}

const SCANNED_KINDS: [&str; 4] = ["user_message", "assistant_message", "command_execution", "file_change"];

#[derive(Clone, Debug)]
struct ResumeRow {
    seq: i64,
    kind: RowKind,
    thread_id: String,
    created_at: String,
    status: String,
    file_paths: Vec<String>,
    text: String,
}

pub struct ResumeRequest {
    pub project: String,
    pub since_seq: Option<i64>,
    pub thread_id: String,
    pub limit: usize,
    pub max_bytes: usize,
    pub scan_limit: usize,
}

fn matching_sentences(text: &str, pattern: &Regex, limit: usize) -> Vec<String> {
    SENTENCE_SPLIT_RE
        .split(text)
        .map(py_strip)
        .filter(|sentence| char_len(sentence) >= 12 && pattern.is_match(sentence))
        .take(limit)
        .map(|sentence| compact_snippet(sentence, ITEM_SNIPPET_CHARS))
        .collect()
}

fn command_input(text: &str) -> &str {
    let after_input = text.split_once("Input:").map(|(_, rest)| rest).unwrap_or(text);
    after_input.split("\nOutput:").next().unwrap_or(after_input)
}

fn command_output(text: &str) -> &str {
    text.split_once("\nOutput:").map(|(_, rest)| rest).unwrap_or("")
}

fn check_outcome(row: &ResumeRow) -> Option<CheckOutcome> {
    if row.kind != RowKind::CommandExecution {
        return None;
    }
    checks::assess(command_input(&row.text), &row.status, command_output(&row.text))
}

fn completion_evidence(rows: &[ResumeRow], claim_index: usize) -> Evidence {
    for row in rows.iter().skip(claim_index + 1).take(CHECK_LOOKAHEAD_ROWS) {
        match row.kind {
            RowKind::FileChange | RowKind::UserMessage | RowKind::AssistantMessage => break,
            RowKind::CommandExecution => match check_outcome(row) {
                Some(CheckOutcome::Passed) => return Evidence::VerifiedByCheck,
                Some(CheckOutcome::Failed) => break,
                Some(CheckOutcome::Unknown) | None => {}
            },
        }
    }
    Evidence::AgentReported
}

fn push_item(items: &mut Vec<Item>, row: &ResumeRow, category: Category, text: String, evidence: Evidence) {
    items.push(Item { category, text, seq: row.seq, thread_id: row.thread_id.clone(), ts: row.created_at.clone(), evidence });
}

fn classify_thread(rows: &[ResumeRow], goal_seq: Option<i64>) -> Vec<Item> {
    let mut items = Vec::new();
    let mut last_check_by_command: BTreeMap<String, (usize, CheckOutcome)> = BTreeMap::new();
    let mut last_human_ask: Option<usize> = None;
    for (index, row) in rows.iter().enumerate() {
        match row.kind {
            RowKind::UserMessage => {
                if !intelligence::is_human_prompt(&row.text, &row.thread_id) {
                    continue;
                }
                last_human_ask = Some(index);
                if goal_seq != Some(row.seq) && DECISION_RE.is_match(&row.text) {
                    push_item(&mut items, row, Category::Decision, compact_snippet(&row.text, ITEM_SNIPPET_CHARS), Evidence::OwnerStated);
                }
                for failed in intelligence::extract_failed_approaches(&[row.text.as_str()], 2) {
                    push_item(&mut items, row, Category::FailedApproach, failed, Evidence::OwnerStated);
                }
                for sentence in matching_sentences(&row.text, &OWNER_OPEN_RE, 2) {
                    push_item(&mut items, row, Category::Open, sentence, Evidence::OwnerStated);
                }
            }
            RowKind::AssistantMessage => {
                last_human_ask = None;
                if OUTCOME_SIGNAL_RE.is_match(&row.text) {
                    let evidence = completion_evidence(rows, index);
                    push_item(&mut items, row, Category::Completed, compact_snippet(&row.text, ITEM_SNIPPET_CHARS), evidence);
                }
                for failed in intelligence::extract_failed_approaches(&[row.text.as_str()], 2) {
                    push_item(&mut items, row, Category::FailedApproach, failed, Evidence::AgentReported);
                }
                for sentence in matching_sentences(&row.text, &AGENT_OPEN_RE, 2) {
                    push_item(&mut items, row, Category::Open, sentence, Evidence::AgentReported);
                }
            }
            RowKind::CommandExecution => {
                if let Some(outcome) = check_outcome(row) {
                    let key = compact_snippet(command_input(&row.text), 80);
                    last_check_by_command.insert(key, (index, outcome));
                }
            }
            RowKind::FileChange => {}
        }
    }
    for (command, (index, outcome)) in last_check_by_command {
        if outcome == CheckOutcome::Failed {
            push_item(&mut items, &rows[index], Category::Open, format!("check still failing: {command}"), Evidence::VerifiedByCheck);
        }
    }
    if let Some(index) = last_human_ask {
        let row = &rows[index];
        push_item(&mut items, row, Category::Open, format!("unanswered: {}", compact_snippet(&row.text, ITEM_SNIPPET_CHARS)), Evidence::OwnerStated);
    }
    items
}

fn placeholders(count: usize) -> String {
    vec!["?"; count].join(",")
}

struct ScanScope {
    base_clause: String,
    base_args: Vec<SqlValue>,
}

impl ScanScope {
    fn new(titles: &[String], thread_id: &str) -> Self {
        let mut base_args: Vec<SqlValue> = titles.iter().cloned().map(SqlValue::Text).collect();
        let mut base_clause = format!("project_title in ({})", placeholders(titles.len()));
        if !thread_id.is_empty() {
            base_clause.push_str(" and thread_id like ? escape '\\'");
            base_args.push(SqlValue::Text(format!("{}%", store::escape_like(thread_id))));
        }
        Self { base_clause, base_args }
    }

    fn range_clause(&self, since_seq: Option<i64>) -> (String, Vec<SqlValue>) {
        match since_seq {
            Some(since) => ("seq > ?".to_string(), vec![SqlValue::Integer(since)]),
            None => (
                format!(
                    "(coalesce(created_at, '') = '' or created_at >= coalesce((select strftime('%Y-%m-%dT%H:%M:%SZ', max(nullif(created_at, '')), '-{DEFAULT_WINDOW_HOURS} hours') from chunks where {}), ''))",
                    self.base_clause
                ),
                self.base_args.clone(),
            ),
        }
    }

    fn where_sql(&self, since_seq: Option<i64>, extra: &str) -> (String, Vec<SqlValue>) {
        let (range, range_args) = self.range_clause(since_seq);
        let mut args = self.base_args.clone();
        args.extend(range_args);
        let mut sql = format!("{} and {}", self.base_clause, range);
        if !extra.is_empty() {
            sql.push_str(" and ");
            sql.push_str(extra);
        }
        (sql, args)
    }
}

struct ResumeData {
    titles: Vec<String>,
    rows: Vec<ResumeRow>,
    scan_capped: bool,
    next_seq: i64,
    cursor_reset: bool,
    first_user_seqs: HashMap<String, i64>,
    goals: HashMap<String, String>,
    indexed_at: Value,
    generation: Value,
}

fn project_max_seq(con: &Connection, titles: &[String]) -> Result<i64> {
    let args: Vec<SqlValue> = titles.iter().cloned().map(SqlValue::Text).collect();
    let sql = format!("select max(seq) from chunks where project_title in ({})", placeholders(titles.len()));
    let max: Option<i64> = con.query_row(&sql, params_from_iter(args.iter()), |r| r.get(0))?;
    Ok(max.unwrap_or(0))
}

fn window_ceiling(con: &Connection, scope: &ScanScope, since_seq: Option<i64>) -> Result<Option<i64>> {
    let (where_sql, args) = scope.where_sql(since_seq, "");
    let sql = format!("select max(seq) from chunks where {where_sql}");
    Ok(con.query_row(&sql, params_from_iter(args.iter()), |r| r.get(0))?)
}

fn load_scanned_rows(con: &Connection, scope: &ScanScope, since_seq: Option<i64>, ceiling: i64, scan_limit: usize) -> Result<(Vec<ResumeRow>, bool)> {
    let extra = format!("kind in ({}) and seq <= ?", placeholders(SCANNED_KINDS.len()));
    let (where_sql, mut args) = scope.where_sql(since_seq, &extra);
    args.extend(SCANNED_KINDS.iter().map(|kind| SqlValue::Text(kind.to_string())));
    args.push(SqlValue::Integer(ceiling));
    args.push(SqlValue::Integer(scan_limit as i64 + 1));
    let order = if since_seq.is_some() { "asc" } else { "desc" };
    let sql = format!(
        "select seq, kind, coalesce(thread_id, ''), coalesce(created_at, ''), coalesce(status, ''), coalesce(file_paths, ''), text
         from chunks where {where_sql} order by seq {order} limit ?"
    );
    let mut stmt = con.prepare(&sql)?;
    let mapped = stmt.query_map(params_from_iter(args.iter()), |r| {
        let text = |index: usize| -> rusqlite::Result<String> { Ok(opt_text(r.get_ref(index)?).unwrap_or_default()) };
        Ok((r.get::<_, i64>(0)?, text(1)?, text(2)?, text(3)?, text(4)?, text(5)?, text(6)?))
    })?;
    let mut rows = Vec::new();
    for entry in mapped {
        let (seq, kind, thread_id, created_at, status, file_paths, body) = entry?;
        let Some(kind) = RowKind::parse(&kind) else { continue };
        let file_paths = match pyjson::parse(&file_paths) {
            Some(Value::Array(paths)) => paths.iter().filter(|p| pyjson::truthy(p)).map(pyjson::py_str).collect(),
            _ => Vec::new(),
        };
        rows.push(ResumeRow { seq, kind, thread_id, created_at, status, file_paths, text: body });
    }
    let capped = rows.len() > scan_limit;
    rows.truncate(scan_limit);
    rows.sort_by_key(|row| row.seq);
    Ok((rows, capped))
}

fn thread_first_user_seqs(con: &Connection, thread_ids: &[String]) -> Result<HashMap<String, i64>> {
    let mut out = HashMap::new();
    for batch in thread_ids.chunks(500) {
        let sql = format!(
            "select thread_id, min(seq) from chunks where kind = 'user_message' and thread_id in ({}) group by thread_id",
            placeholders(batch.len())
        );
        let mut stmt = con.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(batch.iter()), |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        for row in rows {
            let (thread_id, seq) = row?;
            out.insert(thread_id, seq);
        }
    }
    Ok(out)
}

fn thread_goals(con: &Connection, thread_ids: &[String]) -> Result<HashMap<String, String>> {
    let mut out = HashMap::new();
    for batch in thread_ids.chunks(500) {
        let sql = format!("select thread_id, coalesce(goal, '') from thread_summaries where thread_id in ({})", placeholders(batch.len()));
        let mut stmt = con.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(batch.iter()), |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (thread_id, goal) = row?;
            if !goal.is_empty() {
                out.insert(thread_id, goal);
            }
        }
    }
    Ok(out)
}

fn indexed_at(con: &Connection) -> Result<Value> {
    let latest: Option<String> = con.query_row("select max(updated_at) from ingested_files", [], |r| r.get(0))?;
    Ok(latest.map(Value::String).unwrap_or(Value::Null))
}

fn generation(con: &Connection) -> Result<Value> {
    Ok(db::get_meta(con, "active_generation")?.map(Value::String).unwrap_or(Value::Null))
}

fn load_resume_data(store: &MemoryStore, request: &ResumeRequest) -> Result<ResumeData> {
    let inner = store.lock();
    let con = &inner.con;
    let titles = store::resolve_project_titles(con, &request.project)?;
    let mut data = ResumeData {
        titles,
        rows: Vec::new(),
        scan_capped: false,
        next_seq: request.since_seq.unwrap_or(0),
        cursor_reset: false,
        first_user_seqs: HashMap::new(),
        goals: HashMap::new(),
        indexed_at: indexed_at(con)?,
        generation: generation(con)?,
    };
    if data.titles.is_empty() {
        return Ok(data);
    }
    let known_max = project_max_seq(con, &data.titles)?;
    let effective_since = match request.since_seq {
        Some(since) if since > known_max => {
            data.cursor_reset = true;
            data.next_seq = 0;
            None
        }
        other => other,
    };
    let scope = ScanScope::new(&data.titles, &request.thread_id);
    let Some(ceiling) = window_ceiling(con, &scope, effective_since)? else { return Ok(data) };
    let (rows, capped) = load_scanned_rows(con, &scope, effective_since, ceiling, request.scan_limit.max(1))?;
    data.next_seq = match (effective_since, capped) {
        (Some(_), true) => rows.last().map(|row| row.seq).unwrap_or(ceiling),
        _ => ceiling,
    };
    data.scan_capped = capped;
    let thread_ids: Vec<String> = rows.iter().map(|row| row.thread_id.clone()).filter(|id| !id.is_empty()).collect::<HashSet<_>>().into_iter().collect();
    data.first_user_seqs = thread_first_user_seqs(con, &thread_ids)?;
    data.goals = thread_goals(con, &thread_ids)?;
    data.rows = rows;
    Ok(data)
}

fn evidence_rank(evidence: Evidence) -> u8 {
    match evidence {
        Evidence::VerifiedByCheck => 2,
        Evidence::OwnerStated => 1,
        Evidence::AgentReported => 0,
    }
}

fn dedupe(items: Vec<Item>) -> Vec<Item> {
    let mut best: HashMap<(Category, String), Item> = HashMap::new();
    for item in items {
        let key = (item.category, item.text.to_lowercase());
        match best.get(&key) {
            Some(current) if (evidence_rank(current.evidence), current.seq) >= (evidence_rank(item.evidence), item.seq) => {}
            _ => {
                best.insert(key, item);
            }
        }
    }
    let mut kept: Vec<Item> = best.into_values().collect();
    kept.sort_by_key(|item| (item.seq, item.category));
    kept
}

fn finalize_omitted(value: &mut Value, totals: &HashMap<Category, usize>, scan_capped: bool) {
    let mut omitted = serde_json::Map::new();
    for category in Category::ALL {
        let Some(kept) = value.get(category.key()).and_then(Value::as_array).map(Vec::len) else { continue };
        let skipped = totals.get(&category).copied().unwrap_or(0).saturating_sub(kept);
        if skipped > 0 {
            omitted.insert(category.key().into(), json!(skipped));
        }
    }
    let Value::Object(map) = value else { return };
    if map.get("matched_projects").and_then(Value::as_array).is_some_and(Vec::is_empty) {
        map.shift_remove("matched_projects");
    }
    map.shift_remove("omitted");
    if scan_capped || !omitted.is_empty() {
        map.insert("truncated".into(), json!(true));
    }
    if !omitted.is_empty() {
        map.insert("omitted".into(), Value::Object(omitted));
    }
}

fn resume_cap_policy() -> CapPolicy<'static> {
    CapPolicy {
        droppable: &[
            ("completed", DropEnd::Front),
            ("decisions", DropEnd::Front),
            ("open", DropEnd::Front),
            ("failed_approaches", DropEnd::Front),
            ("changed_files", DropEnd::Back),
            ("threads", DropEnd::Back),
            ("matched_projects", DropEnd::Back),
        ],
        clippable: &["project"],
        removable: &["indexed_at", "matched_projects", "omitted"],
        protected: &["project", "since_seq", "next_seq", "cursor_reset", "generation", "truncated"],
    }
}

fn cap_resume(payload: Value, totals: &HashMap<Category, usize>, scan_capped: bool, max_bytes: usize) -> Value {
    let policy = resume_cap_policy();
    let mut budget = max_bytes;
    loop {
        let mut capped = compact::enforce_byte_cap_with(payload.clone(), budget, &policy);
        finalize_omitted(&mut capped, totals, scan_capped);
        let size = compact::compact_len(&capped);
        if size <= max_bytes {
            return capped;
        }
        let overshoot = size - max_bytes;
        if budget <= overshoot {
            if let Value::Object(map) = &mut capped {
                map.shift_remove("omitted");
            }
            return compact::enforce_byte_cap_with(capped, max_bytes, &policy);
        }
        budget -= overshoot;
    }
}

pub fn build_resume(store: &MemoryStore, request: &ResumeRequest) -> Result<Value> {
    let data = load_resume_data(store, request)?;
    if data.titles.is_empty() {
        return Ok(json!({
            "project": request.project,
            "since_seq": request.since_seq,
            "next_seq": data.next_seq,
            "generation": data.generation,
            "indexed_at": data.indexed_at,
            "decisions": [], "completed": [], "open": [], "failed_approaches": [],
            "changed_files": [], "threads": [],
        }));
    }

    let mut by_thread: BTreeMap<String, Vec<ResumeRow>> = BTreeMap::new();
    for row in data.rows {
        by_thread.entry(row.thread_id.clone()).or_default().push(row);
    }

    let mut all_items = Vec::new();
    let mut file_counts: HashMap<String, usize> = HashMap::new();
    let mut threads: Vec<(String, String, i64)> = Vec::new();
    for (thread_id, thread_rows) in by_thread.iter_mut() {
        thread_rows.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.seq.cmp(&b.seq)));
        all_items.extend(classify_thread(thread_rows, data.first_user_seqs.get(thread_id).copied()));
        for row in thread_rows.iter().filter(|row| row.kind == RowKind::FileChange) {
            for path in &row.file_paths {
                *file_counts.entry(path.clone()).or_default() += 1;
            }
        }
        if thread_id.is_empty() {
            continue;
        }
        let title = data.goals.get(thread_id).cloned().or_else(|| {
            thread_rows
                .iter()
                .find(|row| row.kind == RowKind::UserMessage && intelligence::is_human_prompt(&row.text, thread_id))
                .map(|row| row.text.clone())
        });
        let last_seq = thread_rows.iter().map(|row| row.seq).max().unwrap_or(0);
        threads.push((thread_id.clone(), compact_snippet(&title.unwrap_or_default(), TITLE_SNIPPET_CHARS), last_seq));
    }
    threads.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)));
    threads.truncate(MAX_THREADS);

    let mut files: Vec<(String, usize)> = file_counts.into_iter().collect();
    files.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    files.truncate(MAX_CHANGED_FILES);

    let all_items = dedupe(all_items);
    let mut totals: HashMap<Category, usize> = HashMap::new();
    let mut payload = serde_json::Map::new();
    payload.insert("project".into(), json!(request.project));
    payload.insert("since_seq".into(), json!(request.since_seq));
    payload.insert("next_seq".into(), json!(data.next_seq));
    if data.cursor_reset {
        payload.insert("cursor_reset".into(), json!(true));
    }
    payload.insert("generation".into(), data.generation);
    payload.insert("indexed_at".into(), data.indexed_at);
    for category in Category::ALL {
        let matching: Vec<&Item> = all_items.iter().filter(|item| item.category == category).collect();
        totals.insert(category, matching.len());
        let skipped = matching.len().saturating_sub(request.limit);
        payload.insert(category.key().into(), Value::Array(matching.into_iter().skip(skipped).map(Item::to_json).collect()));
    }
    payload.insert(
        "changed_files".into(),
        Value::Array(files.into_iter().map(|(path, count)| json!({"path": path, "count": count})).collect()),
    );
    payload.insert(
        "threads".into(),
        Value::Array(
            threads.into_iter().map(|(thread_id, title, last_seq)| json!({"thread_id": thread_id, "title": title, "last_seq": last_seq})).collect(),
        ),
    );
    if data.titles.len() != 1 || data.titles[0] != request.project {
        payload.insert("matched_projects".into(), json!(data.titles));
    }
    Ok(cap_resume(Value::Object(payload), &totals, data.scan_capped, request.max_bytes))
}
