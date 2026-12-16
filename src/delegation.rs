use crate::catalog::{sync_entity_chunks, ChunkMeta};
use crate::db::{column_names, opt_text};
use crate::pyjson::{float_value, round_to};
use crate::redact::redact_secrets;
use anyhow::Result;
use chrono::DateTime;
use regex::Regex;
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::LazyLock;

pub const DELEGATION_CHUNK_KIND: &str = "delegation_outcome";
pub const ACCEPTANCE_SETTLE_SECONDS: i64 = 3600;
pub const UNKNOWN_ROLE: &str = "unknown";
pub const ROUTE_ROLES: [&str; 15] = [
    "feature",
    "refactoring",
    "bug-fix",
    "perf-issue",
    "hillclimb",
    "judgment",
    "strongest-judgment",
    "thermos",
    "no-comments",
    "swarm",
    "arena",
    "interrogate",
    "review",
    "research",
    "general",
];
const HEADER_SCAN_LINES: usize = 3;
const ROUTE_ID_PATTERN: &str = "rt_[0-9a-z]{26}";

static ROUTE_HEADER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"^(?i:route):\s+({ROUTE_ID_PATTERN})(\s.*)?$")).expect("route header pattern")
});
static REWORK_HEADER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"^(?i:rework-of):\s+({ROUTE_ID_PATTERN})(?:[^0-9a-z_]|$)")).expect("rework header pattern")
});
static REWORK_FIRST_LINE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"^(?i:fix for|re-check of)\s+({ROUTE_ID_PATTERN})(?:[^0-9a-z_]|$)"))
        .expect("rework first line pattern")
});
static DISCARD_LINE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"^(?:(?:[-*+]|\d+\.)\s+)?(?:Discarding\s+({ROUTE_ID_PATTERN})(?:[^0-9a-z_]|$)|Rejected\s+({ROUTE_ID_PATTERN}):)"))
        .expect("discard line pattern")
});
static TOKEN_VALUE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z0-9_-]{1,40}$").expect("token value pattern"));
static INFRASTRUCTURE_ERROR_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(401|403|429|502|503|unauthori[sz]ed|authenticat\w*|auth|authorization|forbidden|quota|rate[ _-]?limit\w*|too many requests|time[ds]?[ _-]?out|timeout|expired|credit\w*|billing|failed to (?:start|spawn|launch)|could not start|cannot start|unable to start|econn\w*|enotfound|network|connection (?:refused|reset|closed)|overloaded)\b",
    )
    .expect("infrastructure error pattern")
});

const COMPLETED_STATUSES: [&str; 6] = ["completed", "complete", "succeeded", "success", "done", "finished"];
const ERRORED_STATUSES: [&str; 8] =
    ["failed", "failure", "error", "errored", "timed_out", "timeout", "startup_failed", "start_failed"];
const TIMEOUT_STATUSES: [&str; 2] = ["timed_out", "timeout"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum DelegationOutcome {
    Accepted,
    ReworkRequired,
    Rejected,
    InfrastructureFailure,
    Unknown,
}

impl DelegationOutcome {
    pub const ALL: [DelegationOutcome; 5] = [
        DelegationOutcome::Accepted,
        DelegationOutcome::ReworkRequired,
        DelegationOutcome::Rejected,
        DelegationOutcome::InfrastructureFailure,
        DelegationOutcome::Unknown,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::ReworkRequired => "rework_required",
            Self::Rejected => "rejected",
            Self::InfrastructureFailure => "infrastructure_failure",
            Self::Unknown => "unknown",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|outcome| outcome.as_str() == value)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouteHeader {
    pub route_id: String,
    pub role: String,
    pub task_kind: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BriefMarkers {
    pub route: Option<RouteHeader>,
    pub rework_of: Vec<String>,
}

pub fn normalize_role(value: &str) -> String {
    let candidate = value.trim().to_lowercase().replace('_', "-");
    if ROUTE_ROLES.contains(&candidate.as_str()) {
        candidate
    } else {
        UNKNOWN_ROLE.to_string()
    }
}

fn parse_route_header_line(line: &str) -> Option<RouteHeader> {
    let captures = ROUTE_HEADER_RE.captures(line)?;
    let route_id = captures[1].to_string();
    let mut role = UNKNOWN_ROLE.to_string();
    let mut task_kind = None;
    for token in captures.get(2).map_or("", |rest| rest.as_str()).split_whitespace() {
        let Some((key, value)) = token.split_once('=') else { continue };
        match key.to_lowercase().as_str() {
            "role" => role = normalize_role(value),
            "task_kind" => {
                let value = value.to_lowercase();
                task_kind = TOKEN_VALUE_RE.is_match(&value).then_some(value);
            }
            _ => {}
        }
    }
    Some(RouteHeader { route_id, role, task_kind })
}

pub fn parse_brief_markers(brief: &str) -> BriefMarkers {
    let mut markers = BriefMarkers::default();
    let header_lines = brief.lines().map(str::trim).filter(|line| !line.is_empty()).take(HEADER_SCAN_LINES);
    for (index, line) in header_lines.enumerate() {
        if markers.route.is_none() {
            if let Some(header) = parse_route_header_line(line) {
                markers.route = Some(header);
                continue;
            }
        }
        let rework_match = REWORK_HEADER_RE
            .captures(line)
            .or_else(|| if index == 0 { REWORK_FIRST_LINE_RE.captures(line) } else { None });
        if let Some(captures) = rework_match {
            let target = captures[1].to_string();
            if !markers.rework_of.contains(&target) {
                markers.rework_of.push(target);
            }
        }
    }
    markers
}

pub fn extract_route_id(brief: &str) -> Option<String> {
    parse_brief_markers(brief).route.map(|header| header.route_id)
}

fn normalize_status(status: &str) -> String {
    status.trim().to_lowercase().replace(['-', ' '], "_")
}

fn parse_epoch(value: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(&value.replace(' ', "T")).ok().map(|parsed| parsed.timestamp())
}

#[derive(Clone, Debug, Default)]
pub struct DelegationFacts {
    pub delegation_id: String,
    pub route_id: Option<String>,
    pub project_id: Option<String>,
    pub parent_thread_id: String,
    pub child_thread_id: Option<String>,
    pub role: String,
    pub task_kind: Option<String>,
    pub provider: String,
    pub model: String,
    pub duration_sec: Option<f64>,
    pub status: String,
    pub started_at: String,
    pub completed_at: String,
    pub has_assistant_output: bool,
    pub error_texts: Vec<String>,
    pub rework_of: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct ParentFacts {
    pub messages: Vec<ParentMessage>,
}

#[derive(Clone, Debug)]
pub struct ParentMessage {
    pub created_at: String,
    pub text: String,
}

#[derive(Clone, Debug)]
pub struct DelegationRecord {
    pub facts: DelegationFacts,
    pub retry_count: i64,
    pub outcome: DelegationOutcome,
}

impl DelegationRecord {
    pub fn to_value(&self) -> Value {
        json!({
            "route_id": self.facts.route_id,
            "project_id": self.facts.project_id,
            "parent_thread_id": self.facts.parent_thread_id,
            "role": self.facts.role,
            "task_kind": self.facts.task_kind,
            "provider": self.facts.provider,
            "model": self.facts.model,
            "duration_sec": self.facts.duration_sec.map(|seconds| float_value(round_to(seconds, 1))),
            "retry_count": self.retry_count,
            "outcome": self.outcome.as_str(),
        })
    }
}

fn is_errored(facts: &DelegationFacts) -> bool {
    ERRORED_STATUSES.contains(&normalize_status(&facts.status).as_str())
}

fn is_completed(facts: &DelegationFacts) -> bool {
    COMPLETED_STATUSES.contains(&normalize_status(&facts.status).as_str())
}

fn is_infrastructure_failure(facts: &DelegationFacts) -> bool {
    if !is_errored(facts) {
        return false;
    }
    let status = normalize_status(&facts.status);
    TIMEOUT_STATUSES.contains(&status.as_str())
        || !facts.has_assistant_output
        || facts.error_texts.iter().any(|text| INFRASTRUCTURE_ERROR_RE.is_match(text))
}

fn is_automatic_notification(text: &str) -> bool {
    text.trim_start().starts_with("<task-notification>")
}

fn rejected_route_ids(message: &ParentMessage) -> Vec<String> {
    if is_automatic_notification(&message.text) {
        return Vec::new();
    }
    message
        .text
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with("Delegated task"))
        .filter_map(|line| DISCARD_LINE_RE.captures(line))
        .filter_map(|captures| captures.get(1).or_else(|| captures.get(2)).map(|found| found.as_str().to_string()))
        .collect()
}

fn started_order(facts: &DelegationFacts) -> (i64, String) {
    (parse_epoch(&facts.started_at).unwrap_or(i64::MAX), facts.delegation_id.clone())
}

fn settled(facts: &DelegationFacts, now_epoch: i64) -> bool {
    parse_epoch(&facts.completed_at).is_some_and(|completed| now_epoch - completed >= ACCEPTANCE_SETTLE_SECONDS)
}

fn reworks(earlier: &DelegationFacts, later: &DelegationFacts) -> bool {
    match &earlier.route_id {
        Some(route_id) => later.route_id.as_ref() != Some(route_id) && later.rework_of.contains(route_id),
        None => false,
    }
}

pub fn classify_parent_delegations(
    mut delegations: Vec<DelegationFacts>,
    parent: &ParentFacts,
    now_epoch: i64,
) -> Vec<DelegationRecord> {
    delegations.sort_by_key(started_order);
    let rejections: Vec<(i64, String)> = parent
        .messages
        .iter()
        .flat_map(|message| {
            let created = parse_epoch(&message.created_at).unwrap_or(i64::MIN);
            rejected_route_ids(message).into_iter().map(move |route_id| (created, route_id))
        })
        .collect();
    let mut records = Vec::with_capacity(delegations.len());
    for (index, facts) in delegations.iter().enumerate() {
        let retry_count = delegations[..index].iter().filter(|earlier| reworks(earlier, facts)).count() as i64;
        let reworked = delegations[index + 1..].iter().any(|later| reworks(facts, later));
        let started_epoch = parse_epoch(&facts.started_at).unwrap_or(i64::MIN);
        let rejected = facts.route_id.as_ref().is_some_and(|route_id| {
            rejections.iter().any(|(created, rejected_id)| *created >= started_epoch && rejected_id == route_id)
        });
        let outcome = if is_infrastructure_failure(facts) {
            DelegationOutcome::InfrastructureFailure
        } else if rejected {
            DelegationOutcome::Rejected
        } else if reworked {
            DelegationOutcome::ReworkRequired
        } else if facts.route_id.is_some() && is_completed(facts) && settled(facts, now_epoch) {
            DelegationOutcome::Accepted
        } else {
            DelegationOutcome::Unknown
        };
        records.push(DelegationRecord { facts: facts.clone(), retry_count, outcome });
    }
    records
}

fn text_column(row: &rusqlite::Row, index: usize) -> rusqlite::Result<String> {
    Ok(row.get_ref(index).map(opt_text)?.unwrap_or_default())
}

fn optional_text_column(row: &rusqlite::Row, index: usize) -> rusqlite::Result<Option<String>> {
    Ok(row.get_ref(index).map(opt_text)?.filter(|value| !value.is_empty()))
}

const DELEGATION_SOURCE_SQL: &str = "
    select s.subagent_id, s.parent_thread_id, s.child_thread_id, s.provider, s.model, s.role, s.route_id,
           s.status, s.started_at, s.completed_at, s.duration_sec
    from subagents s
    where coalesce(s.parent_thread_id, '') != ''
    union all
    select t.thread_id, t.parent_thread_id, t.thread_id, t.default_provider, t.model, '', null,
           '', t.created_at, t.updated_at, null
    from threads t
    where t.thread_id like 'thread:delegated-task:%' and coalesce(t.parent_thread_id, '') != ''
      and t.thread_id not in (select child_thread_id from subagents where coalesce(child_thread_id, '') != '')";

struct ChildEnrichment {
    provider: String,
    model: String,
    thread_created_at: String,
    thread_updated_at: String,
    brief: String,
    has_assistant_output: bool,
    last_run_status: String,
    run_duration_sec: Option<f64>,
    error_texts: Vec<String>,
}

fn enrich_child(cat: &Connection, child_thread_id: &str) -> Result<ChildEnrichment> {
    let (provider, model, thread_created_at, thread_updated_at) = cat
        .query_row(
            "select default_provider, model, created_at, updated_at from threads where thread_id=?",
            [child_thread_id],
            |row| Ok((text_column(row, 0)?, text_column(row, 1)?, text_column(row, 2)?, text_column(row, 3)?)),
        )
        .unwrap_or_default();
    let brief: String = cat
        .query_row(
            "select text from messages where thread_id=? and role='user' order by created_at, message_id limit 1",
            [child_thread_id],
            |row| text_column(row, 0),
        )
        .unwrap_or_default();
    let assistant_messages: i64 = cat.query_row(
        "select count(*) from messages where thread_id=? and role='assistant' and text_len > 0",
        [child_thread_id],
        |row| row.get(0),
    )?;
    let mut last_run_status = String::new();
    let mut run_duration_total = 0.0;
    let mut run_duration_seen = false;
    let mut stmt = cat.prepare("select status, duration_sec from runs where thread_id=? order by ordinal, started_at")?;
    let mut rows = stmt.query([child_thread_id])?;
    while let Some(row) = rows.next()? {
        last_run_status = text_column(row, 0)?;
        if let Ok(seconds) = row.get::<_, f64>(1) {
            run_duration_total += seconds;
            run_duration_seen = true;
        }
    }
    let mut error_texts = Vec::new();
    let mut stmt =
        cat.prepare("select coalesce(output_preview, ''), coalesce(summary, '') from actions where thread_id=? and type='error' limit 8")?;
    let mut rows = stmt.query([child_thread_id])?;
    while let Some(row) = rows.next()? {
        error_texts.push(format!("{} {}", text_column(row, 0)?, text_column(row, 1)?));
    }
    Ok(ChildEnrichment {
        provider,
        model,
        thread_created_at,
        thread_updated_at,
        brief,
        has_assistant_output: assistant_messages > 0,
        last_run_status,
        run_duration_sec: run_duration_seen.then_some(run_duration_total),
        error_texts,
    })
}

fn load_facts(cat: &Connection) -> Result<Vec<DelegationFacts>> {
    let mut stmt = cat.prepare(DELEGATION_SOURCE_SQL)?;
    let sources = stmt
        .query_map([], |row| {
            Ok((
                text_column(row, 0)?,
                text_column(row, 1)?,
                optional_text_column(row, 2)?,
                text_column(row, 3)?,
                text_column(row, 4)?,
                text_column(row, 5)?,
                optional_text_column(row, 6)?,
                text_column(row, 7)?,
                text_column(row, 8)?,
                text_column(row, 9)?,
                row.get::<_, Option<f64>>(10).unwrap_or(None),
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut project_by_thread: HashMap<String, Option<String>> = HashMap::new();
    let mut facts_list = Vec::with_capacity(sources.len());
    for (
        delegation_id,
        parent_thread_id,
        child_thread_id,
        subagent_provider,
        subagent_model,
        subagent_role,
        stored_route_id,
        status,
        started_at,
        completed_at,
        duration_sec,
    ) in sources
    {
        let enrichment = match &child_thread_id {
            Some(child) => Some(enrich_child(cat, child)?),
            None => None,
        };
        let brief = enrichment.as_ref().map(|child| child.brief.as_str()).unwrap_or("");
        let markers = parse_brief_markers(brief);
        let (route_id, role, task_kind) = match markers.route {
            Some(header) => (Some(header.route_id), header.role, header.task_kind),
            None => (stored_route_id, normalize_role(&subagent_role), None),
        };
        let (provider, model) = match &enrichment {
            Some(child) if !child.model.is_empty() => (
                if child.provider.is_empty() { subagent_provider.clone() } else { child.provider.clone() },
                child.model.clone(),
            ),
            _ => (subagent_provider.clone(), subagent_model.clone()),
        };
        let status = if normalize_status(&status).is_empty()
            || !(COMPLETED_STATUSES.contains(&normalize_status(&status).as_str())
                || ERRORED_STATUSES.contains(&normalize_status(&status).as_str()))
        {
            match &enrichment {
                Some(child) if !child.last_run_status.is_empty() => child.last_run_status.clone(),
                _ => status,
            }
        } else {
            status
        };
        let thread_duration = enrichment.as_ref().and_then(|child| {
            let start = parse_epoch(&child.thread_created_at)?;
            let end = parse_epoch(&child.thread_updated_at)?;
            (end >= start).then_some((end - start) as f64)
        });
        let duration_sec = duration_sec
            .or_else(|| enrichment.as_ref().and_then(|child| child.run_duration_sec))
            .or(thread_duration);
        let project_id = match project_by_thread.get(&parent_thread_id) {
            Some(cached) => cached.clone(),
            None => {
                let found = cat
                    .query_row("select project_id from threads where thread_id=?", [&parent_thread_id], |row| {
                        optional_text_column(row, 0)
                    })
                    .unwrap_or(None);
                project_by_thread.insert(parent_thread_id.clone(), found.clone());
                found
            }
        };
        facts_list.push(DelegationFacts {
            delegation_id,
            route_id,
            project_id,
            parent_thread_id,
            child_thread_id,
            role,
            task_kind,
            provider,
            model,
            duration_sec,
            status,
            started_at: if started_at.is_empty() {
                enrichment.as_ref().map(|child| child.thread_created_at.clone()).unwrap_or_default()
            } else {
                started_at
            },
            completed_at,
            has_assistant_output: enrichment.as_ref().is_some_and(|child| child.has_assistant_output),
            error_texts: enrichment.map(|child| child.error_texts).unwrap_or_default(),
            rework_of: markers.rework_of,
        });
    }
    Ok(facts_list)
}

fn load_parent_facts(cat: &Connection, parent_thread_id: &str, earliest_start: &str) -> Result<ParentFacts> {
    let mut stmt = cat.prepare(
        "select coalesce(created_at, ''), coalesce(text, '') from messages
         where thread_id=? and role in ('user', 'assistant') and coalesce(created_at, '') >= ? order by created_at",
    )?;
    let messages = stmt
        .query_map(params![parent_thread_id, earliest_start], |row| {
            Ok(ParentMessage { created_at: text_column(row, 0)?, text: text_column(row, 1)? })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(ParentFacts { messages })
}

pub fn classify_catalog(cat: &Connection, now_epoch: i64) -> Result<Vec<DelegationRecord>> {
    let mut by_parent: BTreeMap<String, Vec<DelegationFacts>> = BTreeMap::new();
    for facts in load_facts(cat)? {
        by_parent.entry(facts.parent_thread_id.clone()).or_default().push(facts);
    }
    let mut records = Vec::new();
    for (parent_thread_id, delegations) in by_parent {
        let earliest_start = delegations.iter().map(|facts| facts.started_at.as_str()).min().unwrap_or("").to_string();
        let parent = load_parent_facts(cat, &parent_thread_id, &earliest_start)?;
        records.extend(classify_parent_delegations(delegations, &parent, now_epoch));
    }
    Ok(records)
}

pub fn ensure_delegation_schema(cat: &Connection) -> Result<()> {
    cat.execute_batch(
        "create table if not exists delegations(
            delegation_id text primary key, route_id text, project_id text, parent_thread_id text,
            child_thread_id text, role text, task_kind text, provider text, model text,
            duration_sec real, retry_count int, outcome text, started_at text, updated_at text
        );
        create index if not exists idx_delegations_parent on delegations(parent_thread_id);
        create index if not exists idx_delegations_route on delegations(route_id);",
    )?;
    for (table, column) in [("subagents", "route_id"), ("actions", "route_id")] {
        if !column_names(cat, table)?.iter().any(|existing| existing == column) {
            cat.execute_batch(&format!("alter table {table} add column {column} text"))?;
        }
    }
    Ok(())
}

fn payload_brief_text(source: &Value) -> Option<String> {
    match source {
        Value::String(text) => Some(text.clone()),
        Value::Object(map) => ["task", "prompt", "message", "input"]
            .into_iter()
            .find_map(|key| map.get(key).and_then(Value::as_str).map(str::to_string)),
        _ => None,
    }
}

pub fn route_id_for_action_payload(payload: &Value, item_type: &str, tool_name: &str) -> Option<String> {
    let source = match item_type {
        "subagent" => payload.get("prompt"),
        _ if tool_name.contains("delegate_task") => payload.get("input"),
        _ => None,
    }?;
    extract_route_id(&payload_brief_text(source)?)
}

pub fn record_action_route_id(cat: &Connection, item_id: &Value, route_id: &str) -> Result<()> {
    if let Some(item_id) = item_id.as_str() {
        cat.execute("update actions set route_id=? where item_id=?", params![route_id, item_id])?;
    }
    Ok(())
}

fn retire_chunks(cat: &Connection, raw_ref: &str, now_iso: &str) -> Result<()> {
    let mut stmt = cat.prepare("select seq, chunk_id from memory_chunks where raw_ref=?")?;
    let retired = stmt
        .query_map([raw_ref], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);
    for (seq, chunk_id) in retired {
        cat.execute("delete from memory_chunks where seq=?", [seq])?;
        cat.execute("delete from search_fts where rowid=?", [seq])?;
        cat.execute(
            "insert into deleted_chunks(chunk_id, deleted_seq, deleted_at) values(?,?,?)",
            params![chunk_id, seq, now_iso],
        )?;
    }
    Ok(())
}

pub struct DelegationIndexStats {
    pub delegations: u64,
    pub upserted: u64,
    pub unchanged: u64,
}

pub fn index_delegations(cat: &Connection, now_iso: &str) -> Result<DelegationIndexStats> {
    ensure_delegation_schema(cat)?;
    let now_epoch = parse_epoch(now_iso).unwrap_or_else(|| chrono::Utc::now().timestamp());
    let records = classify_catalog(cat, now_epoch)?;
    let mut project_titles: HashMap<String, String> = HashMap::new();
    let mut stats = DelegationIndexStats { delegations: records.len() as u64, upserted: 0, unchanged: 0 };
    let live_ids: HashSet<&str> = records.iter().map(|record| record.facts.delegation_id.as_str()).collect();
    let mut stale_stmt = cat.prepare("select delegation_id from delegations")?;
    let stale_ids = stale_stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .filter(|id| !live_ids.contains(id.as_str()))
        .collect::<Vec<_>>();
    drop(stale_stmt);
    for stale in stale_ids {
        cat.execute("delete from delegations where delegation_id=?", [&stale])?;
        retire_chunks(cat, &format!("derived:delegation:{stale}"), now_iso)?;
    }
    for record in &records {
        let facts = &record.facts;
        cat.execute(
            "insert or replace into delegations(
                delegation_id, route_id, project_id, parent_thread_id, child_thread_id, role, task_kind,
                provider, model, duration_sec, retry_count, outcome, started_at, updated_at
             ) values(?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
            params![
                facts.delegation_id,
                facts.route_id,
                facts.project_id,
                facts.parent_thread_id,
                facts.child_thread_id,
                facts.role,
                facts.task_kind,
                facts.provider,
                facts.model,
                facts.duration_sec,
                record.retry_count,
                record.outcome.as_str(),
                facts.started_at,
                now_iso,
            ],
        )?;
        let project_title = match &facts.project_id {
            Some(project_id) => project_titles
                .entry(project_id.clone())
                .or_insert_with(|| {
                    cat.query_row("select title from projects where project_id=?", [project_id], |row| {
                        text_column(row, 0)
                    })
                    .unwrap_or_default()
                })
                .clone(),
            None => String::new(),
        };
        let meta = ChunkMeta {
            thread_id: json!(facts.parent_thread_id),
            project_id: facts.project_id.clone().map_or(Value::Null, Value::String),
            project_title: json!(project_title),
            provider: json!(facts.provider),
            model: json!(facts.model),
            item_id: json!(facts.delegation_id),
            tool_name: json!(DELEGATION_CHUNK_KIND),
            status: json!(record.outcome.as_str()),
            created_at: json!(facts.started_at),
            updated_at: json!(if facts.completed_at.is_empty() { &facts.started_at } else { &facts.completed_at }),
            ..Default::default()
        };
        let text = redact_secrets(&record.to_value().to_string());
        let (up, un) = sync_entity_chunks(
            cat,
            &format!("derived:delegation:{}", facts.delegation_id),
            &format!("t3:delegation:{}", facts.delegation_id),
            DELEGATION_CHUNK_KIND,
            "",
            &text,
            &meta,
            now_iso,
        )?;
        stats.upserted += up;
        stats.unchanged += un;
    }
    Ok(stats)
}

#[derive(Default)]
struct OutcomeTally {
    total: i64,
    by_outcome: HashMap<DelegationOutcome, i64>,
    durations: Vec<f64>,
}

fn median(values: &mut [f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(f64::total_cmp);
    let middle = values.len() / 2;
    Some(if values.len() % 2 == 1 { values[middle] } else { (values[middle - 1] + values[middle]) / 2.0 })
}

fn label_or_unknown(value: Option<&str>) -> String {
    value.map(str::trim).filter(|text| !text.is_empty()).unwrap_or("unknown").to_string()
}

pub fn routing_outcomes_on(con: &Connection, since_days: i64, project: &str) -> Result<Value> {
    let cutoff = (chrono::Utc::now() - chrono::Duration::days(since_days.max(1))).format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let project = project.trim();
    let mut stmt = con.prepare(
        "select text, coalesce(project_title, ''), coalesce(project_id, '') from chunks
         where kind=? and coalesce(created_at, '') >= ?",
    )?;
    let mut tallies: BTreeMap<(String, String, String), OutcomeTally> = BTreeMap::new();
    let mut rows = stmt.query(params![DELEGATION_CHUNK_KIND, cutoff])?;
    while let Some(row) = rows.next()? {
        let text = text_column(row, 0)?;
        let project_title = text_column(row, 1)?;
        let project_id = text_column(row, 2)?;
        if !project.is_empty() && !project_title.eq_ignore_ascii_case(project) && project_id != project {
            continue;
        }
        let Ok(record) = serde_json::from_str::<Value>(&text) else { continue };
        let outcome = record
            .get("outcome")
            .and_then(Value::as_str)
            .and_then(DelegationOutcome::parse)
            .unwrap_or(DelegationOutcome::Unknown);
        let key = (
            label_or_unknown(record.get("role").and_then(Value::as_str)),
            label_or_unknown(record.get("provider").and_then(Value::as_str)),
            label_or_unknown(record.get("model").and_then(Value::as_str)),
        );
        let tally = tallies.entry(key).or_default();
        tally.total += 1;
        *tally.by_outcome.entry(outcome).or_insert(0) += 1;
        if let Some(seconds) = record.get("duration_sec").and_then(Value::as_f64) {
            tally.durations.push(seconds);
        }
    }
    let mut groups: Vec<Value> = tallies
        .into_iter()
        .map(|((role, provider, model), mut tally)| {
            let count = |outcome: DelegationOutcome| tally.by_outcome.get(&outcome).copied().unwrap_or(0);
            json!({
                "role": role,
                "provider": provider,
                "model": model,
                "n": tally.total,
                "accepted": count(DelegationOutcome::Accepted),
                "rework_required": count(DelegationOutcome::ReworkRequired),
                "rejected": count(DelegationOutcome::Rejected),
                "infrastructure_failure": count(DelegationOutcome::InfrastructureFailure),
                "unknown": count(DelegationOutcome::Unknown),
                "median_duration_sec": median(&mut tally.durations).map_or(Value::Null, |seconds| float_value(round_to(seconds, 1))),
            })
        })
        .collect();
    groups.sort_by_key(|group| std::cmp::Reverse(group["n"].as_i64().unwrap_or(0)));
    let mut payload = json!({"since_days": since_days.max(1), "since": cutoff, "groups": groups});
    if !project.is_empty() {
        payload["project"] = json!(project);
    }
    Ok(payload)
}
