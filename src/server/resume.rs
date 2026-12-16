use crate::compact::{self, DropEnd};
use crate::db::opt_text;
use crate::pyjson;
use crate::server::intelligence::{self, DECISION_RE, OUTCOME_SIGNAL_RE};
use crate::server::store::MemoryStore;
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

const MAX_SCANNED_ROWS: i64 = 20_000;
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

static CHECK_COMMAND_RE: LazyLock<Regex> = LazyLock::new(|| {
    rx(concat!(
        r"(?i)\b(cargo\s+(test|build|check|clippy)|(npm|pnpm|yarn)\s+(run\s+)?(test|build|lint|typecheck)|",
        r"pytest|go\s+(test|build|vet)|make\s+(test|check|build)|tsc|ruff|mypy|eslint|",
        r"swift\s+(test|build)|gradlew?\s+(test|build)|mvn\s+(test|verify))\b"
    ))
});

static CHECK_FAILURE_RE: LazyLock<Regex> =
    LazyLock::new(|| rx(r"(test result: FAILED|\bFAILED\b|\b[1-9][0-9]* failed\b|error\[E[0-9]+\]|Traceback \(most recent call last\))"));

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CheckOutcome {
    Passed,
    Failed,
}

pub struct ResumeRequest {
    pub project: String,
    pub since_seq: Option<i64>,
    pub thread_id: String,
    pub limit: usize,
    pub max_bytes: usize,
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

fn check_outcome(row: &ResumeRow) -> Option<CheckOutcome> {
    if row.kind != RowKind::CommandExecution || !CHECK_COMMAND_RE.is_match(command_input(&row.text)) {
        return None;
    }
    let output = row.text.split_once("\nOutput:").map(|(_, rest)| rest).unwrap_or("");
    match row.status.as_str() {
        "failed" => Some(CheckOutcome::Failed),
        "completed" if CHECK_FAILURE_RE.is_match(output) => Some(CheckOutcome::Failed),
        "completed" => Some(CheckOutcome::Passed),
        _ => None,
    }
}

fn completion_evidence(rows: &[ResumeRow], claim_index: usize) -> Evidence {
    for row in rows.iter().skip(claim_index + 1).take(CHECK_LOOKAHEAD_ROWS) {
        if row.kind == RowKind::FileChange {
            break;
        }
        match check_outcome(row) {
            Some(CheckOutcome::Passed) => return Evidence::VerifiedByCheck,
            Some(CheckOutcome::Failed) => break,
            None => {}
        }
    }
    Evidence::AgentReported
}

fn push_item(items: &mut Vec<Item>, row: &ResumeRow, category: Category, text: String, evidence: Evidence) {
    items.push(Item { category, text, seq: row.seq, thread_id: row.thread_id.clone(), ts: row.created_at.clone(), evidence });
}

fn classify_thread(rows: &[ResumeRow], thread_starts_in_scan: bool) -> Vec<Item> {
    let mut items = Vec::new();
    let goal_seq = if thread_starts_in_scan {
        rows.iter()
            .find(|row| row.kind == RowKind::UserMessage && intelligence::is_human_prompt(&row.text, &row.thread_id))
            .map(|row| row.seq)
    } else {
        None
    };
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

fn resolve_project_titles(con: &Connection, project: &str) -> Result<Vec<String>> {
    let mut stmt = con.prepare("select distinct project_title from chunks where project_title is not null and project_title != ''")?;
    let titles = stmt.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    let wanted = project.to_lowercase();
    let exact: Vec<String> = titles.iter().filter(|title| title.to_lowercase() == wanted).cloned().collect();
    if !exact.is_empty() {
        return Ok(exact);
    }
    let mut partial: Vec<String> = titles.into_iter().filter(|title| title.to_lowercase().contains(&wanted)).collect();
    partial.sort();
    Ok(partial)
}

fn placeholders(count: usize) -> String {
    vec!["?"; count].join(",")
}

fn load_rows(con: &Connection, titles: &[String], request: &ResumeRequest) -> Result<(Vec<ResumeRow>, bool)> {
    let mut args: Vec<SqlValue> = titles.iter().cloned().map(SqlValue::Text).collect();
    let mut clauses = vec![
        format!("project_title in ({})", placeholders(titles.len())),
        format!("kind in ({})", placeholders(SCANNED_KINDS.len())),
    ];
    args.extend(SCANNED_KINDS.iter().map(|kind| SqlValue::Text(kind.to_string())));
    match request.since_seq {
        Some(since) => {
            clauses.push("seq > ?".into());
            args.push(SqlValue::Integer(since));
        }
        None => {
            clauses.push(format!(
                "created_at >= (select strftime('%Y-%m-%dT%H:%M:%SZ', max(created_at), '-{DEFAULT_WINDOW_HOURS} hours')
                                from chunks where project_title in ({}))",
                placeholders(titles.len())
            ));
            args.extend(titles.iter().cloned().map(SqlValue::Text));
        }
    }
    if !request.thread_id.is_empty() {
        clauses.push("thread_id like ? escape '\\'".into());
        args.push(SqlValue::Text(format!("{}%", crate::server::store::escape_like(&request.thread_id))));
    }
    args.push(SqlValue::Integer(MAX_SCANNED_ROWS + 1));
    let sql = format!(
        "select seq, kind, coalesce(thread_id, ''), coalesce(created_at, ''), coalesce(status, ''), coalesce(file_paths, ''), text
         from chunks where {} order by seq desc limit ?",
        clauses.join(" and ")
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
    let capped = rows.len() as i64 > MAX_SCANNED_ROWS;
    rows.truncate(MAX_SCANNED_ROWS as usize);
    rows.reverse();
    Ok((rows, capped))
}

fn project_max_seq(con: &Connection, titles: &[String], thread_id: &str) -> Result<i64> {
    let mut args: Vec<SqlValue> = titles.iter().cloned().map(SqlValue::Text).collect();
    let mut sql = format!("select max(seq) from chunks where project_title in ({})", placeholders(titles.len()));
    if !thread_id.is_empty() {
        sql.push_str(" and thread_id like ? escape '\\'");
        args.push(SqlValue::Text(format!("{}%", crate::server::store::escape_like(thread_id))));
    }
    let max: Option<i64> = con.query_row(&sql, params_from_iter(args.iter()), |r| r.get(0))?;
    Ok(max.unwrap_or(0))
}

fn thread_first_seqs(con: &Connection, thread_ids: &[String]) -> Result<HashMap<String, i64>> {
    let mut out = HashMap::new();
    for batch in thread_ids.chunks(500) {
        let sql = format!("select thread_id, min(seq) from chunks where thread_id in ({}) group by thread_id", placeholders(batch.len()));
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

fn dedupe(items: Vec<Item>) -> Vec<Item> {
    let mut seen = HashSet::new();
    items.into_iter().filter(|item| seen.insert((item.category, item.text.to_lowercase()))).collect()
}

pub fn build_resume(store: &MemoryStore, request: &ResumeRequest) -> Result<Value> {
    let inner = store.lock();
    let con = &inner.con;
    let titles = resolve_project_titles(con, &request.project)?;
    let empty_payload = |next_seq: i64| {
        json!({
            "project": request.project,
            "since_seq": request.since_seq,
            "next_seq": next_seq,
            "indexed_at": Value::Null,
            "decisions": [], "completed": [], "open": [], "failed_approaches": [],
            "changed_files": [], "threads": [],
        })
    };
    if titles.is_empty() {
        return Ok(empty_payload(request.since_seq.unwrap_or(0)));
    }
    let (rows, capped) = load_rows(con, &titles, request)?;
    let next_seq = project_max_seq(con, &titles, &request.thread_id)?.max(request.since_seq.unwrap_or(0));

    let mut by_thread: BTreeMap<String, Vec<ResumeRow>> = BTreeMap::new();
    for row in &rows {
        by_thread.entry(row.thread_id.clone()).or_default().push(row.clone());
    }
    let thread_ids: Vec<String> = by_thread.keys().filter(|id| !id.is_empty()).cloned().collect();
    let first_seqs = thread_first_seqs(con, &thread_ids)?;
    let goals = thread_goals(con, &thread_ids)?;

    let mut all_items = Vec::new();
    let mut file_counts: HashMap<String, usize> = HashMap::new();
    let mut threads: Vec<(String, String, i64)> = Vec::new();
    for (thread_id, thread_rows) in by_thread.iter_mut() {
        thread_rows.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.seq.cmp(&b.seq)));
        let first_in_scan = thread_rows.iter().map(|row| row.seq).min().unwrap_or(0);
        let starts_in_scan = first_seqs.get(thread_id).is_some_and(|first| *first == first_in_scan);
        all_items.extend(classify_thread(thread_rows, starts_in_scan));
        for row in thread_rows.iter().filter(|row| row.kind == RowKind::FileChange) {
            for path in &row.file_paths {
                *file_counts.entry(path.clone()).or_default() += 1;
            }
        }
        let title = goals.get(thread_id).cloned().or_else(|| {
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

    all_items.sort_by_key(|item| item.seq);
    let all_items = dedupe(all_items);
    let mut omitted = serde_json::Map::new();
    let mut payload = serde_json::Map::new();
    payload.insert("project".into(), json!(request.project));
    payload.insert("since_seq".into(), json!(request.since_seq));
    payload.insert("next_seq".into(), json!(next_seq));
    payload.insert("indexed_at".into(), indexed_at(con)?);
    for category in Category::ALL {
        let matching: Vec<&Item> = all_items.iter().filter(|item| item.category == category).collect();
        let skipped = matching.len().saturating_sub(request.limit);
        if skipped > 0 {
            omitted.insert(category.key().into(), json!(skipped));
        }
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
    if titles.len() != 1 || titles[0] != request.project {
        payload.insert("matched_projects".into(), json!(titles));
    }
    let mut value = Value::Object(payload);
    if capped || !omitted.is_empty() {
        value["truncated"] = json!(true);
        if !omitted.is_empty() {
            value["omitted"] = Value::Object(omitted);
        }
    }
    Ok(compact::enforce_byte_cap(
        value,
        request.max_bytes,
        &[
            ("completed", DropEnd::Front),
            ("decisions", DropEnd::Front),
            ("open", DropEnd::Front),
            ("failed_approaches", DropEnd::Front),
            ("changed_files", DropEnd::Back),
            ("threads", DropEnd::Back),
        ],
        &["project"],
    ))
}
