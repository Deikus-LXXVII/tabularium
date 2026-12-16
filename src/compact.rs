use crate::pyjson::{self, py_str, truthy};
use crate::text::{char_prefix, trim_ellipsis};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

pub const COMPACT_MARKER: &str = "compact";
pub const DEFAULT_BRIEF_BYTES: usize = 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BriefScope {
    Project,
    Global,
    ProjectThenGlobal,
}

impl BriefScope {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "project" => Some(Self::Project),
            "global" => Some(Self::Global),
            "project_then_global" => Some(Self::ProjectThenGlobal),
            _ => None,
        }
    }

    pub fn default_for(project: &str) -> Self {
        if project.is_empty() {
            Self::Global
        } else {
            Self::Project
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::Global => "global",
            Self::ProjectThenGlobal => "project_then_global",
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct BriefMeta {
    pub scope: Option<BriefScope>,
    pub widened: bool,
    pub fallback: bool,
    pub scope_unverified: bool,
    pub matched_projects: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropEnd {
    Front,
    Back,
}

pub fn compact_len(value: &Value) -> usize {
    pyjson::compact(value).len()
}

fn longest_array_key(value: &Value, droppable: &[(&str, DropEnd)]) -> Option<(String, DropEnd)> {
    let mut best: Option<(String, DropEnd, usize)> = None;
    for (key, end) in droppable {
        let len = value.get(*key).and_then(Value::as_array).map(Vec::len).unwrap_or(0);
        if len > 0 && best.as_ref().is_none_or(|(_, _, best_len)| len > *best_len) {
            best = Some(((*key).to_string(), *end, len));
        }
    }
    best.map(|(key, end, _)| (key, end))
}

fn longest_string_key(value: &Value, clippable: &[&str]) -> Option<String> {
    let mut best: Option<(String, usize)> = None;
    for key in clippable {
        let len = value.get(*key).and_then(Value::as_str).map(|s| s.chars().count()).unwrap_or(0);
        if len > 0 && best.as_ref().is_none_or(|(_, best_len)| len > *best_len) {
            best = Some(((*key).to_string(), len));
        }
    }
    best.map(|(key, _)| key)
}

pub struct CapPolicy<'a> {
    pub droppable: &'a [(&'a str, DropEnd)],
    pub clippable: &'a [&'a str],
    pub removable: &'a [&'a str],
    pub protected: &'a [&'a str],
}

pub fn enforce_byte_cap(value: Value, max_bytes: usize, droppable: &[(&str, DropEnd)], clippable: &[&str]) -> Value {
    enforce_byte_cap_with(value, max_bytes, &CapPolicy { droppable, clippable, removable: &[], protected: &["compact"] })
}

fn clip_longest_strings(value: &mut Value, keys: &[&str], max_bytes: usize) {
    while compact_len(value) > max_bytes {
        let Some(key) = longest_string_key(value, keys) else { break };
        let current = text_of(value, &key);
        let shorter = char_prefix(&current, current.chars().count() / 2).to_string();
        value[key.as_str()] = json!(shorter);
    }
}

pub fn enforce_byte_cap_with(mut value: Value, max_bytes: usize, policy: &CapPolicy) -> Value {
    if compact_len(&value) <= max_bytes {
        return value;
    }
    if let Value::Object(map) = &mut value {
        map.insert("truncated".into(), json!(true));
    }
    while compact_len(&value) > max_bytes {
        let Some((key, end)) = longest_array_key(&value, policy.droppable) else { break };
        if let Some(items) = value.get_mut(&key).and_then(Value::as_array_mut) {
            match end {
                DropEnd::Front => {
                    items.remove(0);
                }
                DropEnd::Back => {
                    items.pop();
                }
            }
        }
    }
    clip_longest_strings(&mut value, policy.clippable, max_bytes);
    for key in policy.removable {
        if compact_len(&value) <= max_bytes {
            break;
        }
        if let Value::Object(map) = &mut value {
            map.shift_remove(*key);
        }
    }
    if compact_len(&value) > max_bytes {
        let mut kept = Map::new();
        if let Value::Object(map) = &value {
            for key in policy.protected {
                if let Some(entry) = map.get(*key) {
                    kept.insert((*key).to_string(), entry.clone());
                }
            }
        }
        kept.insert("truncated".into(), json!(true));
        let mut minimal = Value::Object(kept);
        clip_longest_strings(&mut minimal, policy.protected, max_bytes);
        if compact_len(&minimal) > max_bytes {
            return json!({"truncated": true});
        }
        return minimal;
    }
    value
}

fn field<'a>(item: &'a Value, key: &str) -> &'a Value {
    item.get(key).unwrap_or(&Value::Null)
}

fn text_of(item: &Value, key: &str) -> String {
    match field(item, key) {
        Value::Null => String::new(),
        other if !truthy(other) => String::new(),
        other => py_str(other),
    }
}

fn prefix(item: &Value, key: &str, limit: usize) -> String {
    char_prefix(&text_of(item, key), limit).to_string()
}

fn first_items(value: &Value, count: usize) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().take(count).cloned().collect()),
        Value::Null => json!([]),
        other if !truthy(other) => json!([]),
        other => other.clone(),
    }
}

fn keep_present(entries: Vec<(&str, Value)>) -> Value {
    let mut out = Map::new();
    for (key, value) in entries {
        let empty = match &value {
            Value::Null => true,
            Value::String(text) => text.is_empty(),
            Value::Array(items) => items.is_empty(),
            _ => false,
        };
        if !empty {
            out.insert(key.to_string(), value);
        }
    }
    Value::Object(out)
}

pub fn mark(mut value: Value) -> Value {
    if let Value::Object(map) = &mut value {
        map.insert(COMPACT_MARKER.into(), json!(true));
    }
    value
}

pub fn is_marked(value: &Value) -> bool {
    value.get(COMPACT_MARKER) == Some(&Value::Bool(true))
}

pub fn compact_hit(item: &Value, max_chars: usize) -> Value {
    let mut out = Map::new();
    out.insert("score".into(), field(item, "score").clone());
    out.insert("date".into(), json!(prefix(item, "created_at", 16)));
    out.insert("thread_id".into(), json!(text_of(item, "thread_id")));
    out.insert("text".into(), json!(trim_ellipsis(&text_of(item, "text"), max_chars)));
    out.insert("project".into(), json!(text_of(item, "project_title")));
    for (source, target) in [("kind", "kind"), ("model", "model"), ("tool_name", "tool"), ("status", "status")] {
        if truthy(field(item, source)) {
            out.insert(target.into(), field(item, source).clone());
        }
    }
    if truthy(field(item, "file_paths")) {
        out.insert("files".into(), first_items(field(item, "file_paths"), 5));
    }
    Value::Object(out)
}

pub fn compact_search(data: &Value, max_chars: usize) -> Value {
    let mut seen = HashSet::new();
    let mut results = Vec::new();
    for item in field(data, "results").as_array().into_iter().flatten() {
        let hit = compact_hit(item, max_chars);
        let key = (text_of(&hit, "thread_id"), text_of(&hit, "text"));
        if seen.insert(key) {
            results.push(hit);
        }
    }
    let mut out = Map::new();
    out.insert("query".into(), field(data, "query").clone());
    out.insert("mode".into(), field(data, "mode").clone());
    out.insert("count".into(), json!(results.len()));
    out.insert("elapsed_ms".into(), field(data, "elapsed_ms").clone());
    let empty = results.is_empty();
    out.insert("results".into(), Value::Array(results));
    if empty {
        out.insert("hint".into(), json!("No hits; try mode='fts' for exact symbols or remove narrow filters."));
    }
    mark(Value::Object(out))
}

pub fn compact_thread_chunk(item: &Value, max_chars: usize) -> Value {
    let mut out = Map::new();
    if field(item, "seq").is_number() {
        out.insert("seq".into(), field(item, "seq").clone());
    }
    out.insert("date".into(), json!(prefix(item, "created_at", 16)));
    out.insert("kind".into(), json!(text_of(item, "kind")));
    out.insert("text".into(), json!(trim_ellipsis(&text_of(item, "text"), max_chars)));
    for (source, target) in [("model", "model"), ("tool_name", "tool"), ("status", "status")] {
        if truthy(field(item, source)) {
            out.insert(target.into(), field(item, source).clone());
        }
    }
    Value::Object(out)
}

pub fn compact_thread(data: &Value, max_chars: usize) -> Value {
    let chunks: Vec<Value> = field(data, "chunks")
        .as_array()
        .into_iter()
        .flatten()
        .map(|chunk| compact_thread_chunk(chunk, max_chars))
        .collect();
    let mut out = Map::new();
    out.insert("thread_id".into(), field(data, "thread_id").clone());
    out.insert("count".into(), field(data, "count").clone());
    if truthy(field(data, "window")) {
        out.insert("window".into(), field(data, "window").clone());
    }
    out.insert("chunks".into(), Value::Array(chunks));
    mark(Value::Object(out))
}

pub fn compact_projects(data: &Value) -> Value {
    let mut projects = Vec::new();
    for proj in field(data, "projects").as_array().into_iter().flatten() {
        let recent: Vec<Value> = field(proj, "recent_threads")
            .as_array()
            .into_iter()
            .flatten()
            .take(2)
            .filter(|t| t.is_object())
            .map(|t| {
                let goal = if truthy(field(t, "goal")) { text_of(t, "goal") } else { text_of(t, "title") };
                let date = if truthy(field(t, "updated_at")) { text_of(t, "updated_at") } else { text_of(t, "date") };
                json!({
                    "id": char_prefix(&text_of(t, "thread_id"), 18),
                    "date": char_prefix(&date, 10),
                    "goal": trim_ellipsis(&goal, 110),
                })
            })
            .collect();
        projects.push(keep_present(vec![
            ("project", field(proj, "project").clone()),
            ("threads", field(proj, "threads").clone()),
            ("active_7d", field(proj, "active_7d").clone()),
            ("last", json!(prefix(proj, "last_activity", 10))),
            ("top_models", first_items(field(proj, "top_models"), 3)),
            ("top_files", first_items(field(proj, "top_files"), 5)),
            ("recent", Value::Array(recent)),
        ]));
    }
    mark(json!({"count": projects.len(), "projects": projects}))
}

pub fn compact_text_or_list(value: &Value, max_items: usize, max_chars: usize) -> Value {
    match value {
        Value::String(text) => json!(trim_ellipsis(text, max_chars)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .take(max_items)
                .filter(|x| !x.is_null())
                .map(py_str)
                .filter(|x| !crate::text::py_strip(x).is_empty())
                .map(|x| json!(trim_ellipsis(&x, 180)))
                .collect(),
        ),
        _ => Value::Null,
    }
}

pub fn compact_distilled_card(item: &Value) -> Value {
    keep_present(vec![
        ("score", field(item, "score").clone()),
        ("date", json!(prefix(item, "updated_at", 10))),
        ("project", json!(text_of(item, "project"))),
        ("thread_id", json!(text_of(item, "thread_id"))),
        ("goal", json!(trim_ellipsis(&text_of(item, "goal"), 240))),
        ("decisions", compact_text_or_list(field(item, "decisions"), 4, 240)),
        ("outcomes", compact_text_or_list(field(item, "outcomes"), 4, 240)),
        ("failed_approaches", compact_text_or_list(field(item, "failed_approaches"), 3, 200)),
        ("files", first_items(field(item, "files"), 6)),
    ])
}

pub fn compact_distilled_cards(data: &Value) -> Value {
    let cards: Vec<Value> = field(data, "results").as_array().into_iter().flatten().map(compact_distilled_card).collect();
    mark(json!({"query": field(data, "query"), "count": cards.len(), "results": cards}))
}

pub fn compact_error_fix(item: &Value, max_chars: usize) -> Value {
    let category = text_of(item, "category");
    let category = if category == "code" { String::new() } else { category };
    keep_present(vec![
        ("category", json!(category)),
        ("date", json!(prefix(item, "date", 10))),
        ("project", json!(text_of(item, "project"))),
        ("thread_id", json!(text_of(item, "thread_id"))),
        ("tool", json!(text_of(item, "tool"))),
        ("error", json!(trim_ellipsis(&text_of(item, "error"), max_chars))),
        ("fix", json!(trim_ellipsis(&text_of(item, "fix"), max_chars))),
        ("files", first_items(field(item, "files"), 5)),
        ("resolution", json!(text_of(item, "resolution"))),
        ("confidence", json!(text_of(item, "confidence"))),
        ("evidence", field(item, "evidence").clone()),
        ("warning", json!(text_of(item, "warning"))),
        ("source_ref", json!(text_of(item, "source_ref"))),
    ])
}

pub fn compact_error_fixes(data: &Value, max_chars: usize) -> Value {
    let items: Vec<Value> =
        field(data, "results").as_array().into_iter().flatten().map(|r| compact_error_fix(r, max_chars)).collect();
    mark(json!({"query": field(data, "query"), "count": items.len(), "results": items}))
}

fn runs_of(item: &Value) -> i64 {
    match field(item, "runs") {
        Value::Number(number) => number.as_i64().or_else(|| number.as_f64().map(|f| f as i64)).unwrap_or(0),
        Value::String(text) => text.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

fn sorted_by_runs(value: &Value) -> Vec<Value> {
    let mut items: Vec<Value> = value.as_array().cloned().unwrap_or_default();
    items.sort_by_key(|item| std::cmp::Reverse(runs_of(item)));
    items
}

pub fn compact_analytics(data: &Value) -> Value {
    let models = sorted_by_runs(field(data, "models"));
    let by_project = sorted_by_runs(field(data, "by_project"));
    let mut out = Map::new();
    out.insert("window_days".into(), field(data, "window_days").clone());
    out.insert("since".into(), json!(prefix(data, "since", 10)));
    out.insert("models".into(), Value::Array(models.iter().take(10).cloned().collect()));
    out.insert("by_project".into(), Value::Array(by_project.iter().take(10).cloned().collect()));
    if models.len() > 10 || by_project.len() > 10 {
        out.insert("truncated".into(), json!(true));
        out.insert("total_models".into(), json!(models.len()));
        out.insert("total_by_project".into(), json!(by_project.len()));
    }
    mark(Value::Object(out))
}

pub fn compact_audit(data: &Value) -> Value {
    mark(json!({
        "window_days": field(data, "window_days"),
        "chunks_in_window": field(data, "chunks_in_window"),
        "compliance": field(data, "compliance"),
        "alerts": first_items(field(data, "alerts"), usize::MAX),
        "top_failing_tools": first_items(field(data, "top_failing_tools"), 8),
        "top_error_signatures": first_items(field(data, "top_error_signatures"), 8),
        "models": first_items(field(data, "models"), 8),
    }))
}

struct BriefLimits {
    goal: usize,
    outcome: usize,
    failed: usize,
    error: usize,
    fix: usize,
    hit: usize,
    files: usize,
}

impl BriefLimits {
    fn scaled(scale: f64) -> Self {
        let at = |base: f64, floor: usize| ((base * scale) as usize).max(floor);
        Self {
            goal: at(150.0, 40),
            outcome: at(170.0, 40),
            failed: at(120.0, 30),
            error: at(140.0, 40),
            fix: at(170.0, 40),
            hit: at(200.0, 50),
            files: if scale >= 0.6 { 5 } else { 3 },
        }
    }
}

fn as_list(value: &Value) -> Vec<String> {
    match value {
        Value::Array(items) => items.iter().filter(|x| truthy(x)).map(py_str).collect(),
        Value::String(text) if !text.is_empty() => text
            .split(" || ")
            .flat_map(|part| part.split(" | "))
            .map(|part| part.trim().to_string())
            .filter(|part| !part.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

fn hot_files(distilled: &[Value], fixes: &[Value], hits: &[Value], limit: usize) -> Vec<String> {
    let mut counts: HashMap<String, (usize, usize)> = HashMap::new();
    let mut order = 0usize;
    let mut bump = |path: String, weight: usize| {
        let next = order;
        let entry = counts.entry(path).or_insert((0, next));
        entry.0 += weight;
        order += 1;
    };
    for hit in hits {
        for path in as_list(field(hit, "file_paths")).into_iter().chain(as_list(field(hit, "files"))) {
            bump(path, 3);
        }
    }
    for fix in fixes {
        for path in as_list(field(fix, "files")) {
            bump(path, 2);
        }
    }
    for card in distilled {
        for path in as_list(field(card, "files")) {
            bump(path, 1);
        }
    }
    let mut ranked: Vec<(String, (usize, usize))> = counts.into_iter().collect();
    ranked.sort_by(|a, b| b.1 .0.cmp(&a.1 .0).then(a.1 .1.cmp(&b.1 .1)));
    ranked.into_iter().take(limit).map(|(path, _)| path).collect()
}

fn brief_card(card: &Value, limits: &BriefLimits) -> Value {
    let outcomes = as_list(field(card, "outcomes"));
    let failed: Vec<Value> =
        as_list(field(card, "failed_approaches")).iter().take(2).map(|f| json!(trim_ellipsis(f, limits.failed))).collect();
    keep_present(vec![
        ("date", json!(prefix(card, "updated_at", 10))),
        ("project", json!(char_prefix(&text_of(card, "project"), 40))),
        ("thread_id", json!(char_prefix(&text_of(card, "thread_id"), 24))),
        ("goal", json!(trim_ellipsis(&text_of(card, "goal"), limits.goal))),
        ("outcome", json!(trim_ellipsis(outcomes.last().map(String::as_str).unwrap_or(""), limits.outcome))),
        ("failed", Value::Array(failed)),
    ])
}

fn brief_fix(fix: &Value, limits: &BriefLimits) -> Value {
    let category = text_of(fix, "category");
    let category = if category == "code" { String::new() } else { category };
    keep_present(vec![
        ("category", json!(category)),
        ("date", json!(prefix(fix, "date", 10))),
        ("project", json!(char_prefix(&text_of(fix, "project"), 40))),
        ("error", json!(trim_ellipsis(&text_of(fix, "error"), limits.error))),
        ("fix", json!(trim_ellipsis(&text_of(fix, "fix"), limits.fix))),
        ("resolution", json!(text_of(fix, "resolution"))),
        ("confidence", json!(text_of(fix, "confidence"))),
        ("warning", json!(trim_ellipsis(&text_of(fix, "warning"), limits.failed))),
    ])
}

fn brief_hit(hit: &Value, limits: &BriefLimits) -> Value {
    let mut out = keep_present(vec![
        ("date", json!(prefix(hit, "created_at", 10))),
        ("thread_id", json!(char_prefix(&text_of(hit, "thread_id"), 24))),
        ("kind", json!(text_of(hit, "kind"))),
        ("text", json!(trim_ellipsis(&text_of(hit, "text"), limits.hit))),
    ]);
    if let Value::Object(map) = &mut out {
        map.insert("project".into(), json!(text_of(hit, "project_title")));
    }
    out
}

fn dedup_hits(hits: &[Value]) -> Vec<Value> {
    let mut seen = HashSet::new();
    hits.iter()
        .filter(|hit| seen.insert((text_of(hit, "thread_id"), text_of(hit, "text"))))
        .cloned()
        .collect()
}

pub fn build_brief(project: &str, query: &str, distilled: &Value, errors: &Value, search: &Value, max_bytes: usize) -> Value {
    build_brief_scoped(project, query, distilled, errors, search, max_bytes, BriefMeta::default())
}

pub fn build_brief_scoped(
    project: &str,
    query: &str,
    distilled: &Value,
    errors: &Value,
    search: &Value,
    max_bytes: usize,
    meta: BriefMeta,
) -> Value {
    let cards: Vec<Value> = field(distilled, "results").as_array().into_iter().flatten().take(2).cloned().collect();
    let fixes: Vec<Value> = field(errors, "results").as_array().into_iter().flatten().take(2).cloned().collect();
    let all_hits: Vec<Value> = field(search, "results").as_array().cloned().unwrap_or_default();
    let hits: Vec<Value> = dedup_hits(&all_hits).into_iter().take(3).collect();
    let mut last = Value::Null;
    for scale in [1.0, 0.8, 0.6, 0.45, 0.35, 0.25] {
        let limits = BriefLimits::scaled(scale);
        let mut brief = mark(keep_present(vec![
            ("project", json!(project)),
            ("query", json!(query)),
            ("distilled", Value::Array(cards.iter().map(|c| brief_card(c, &limits)).collect())),
            ("error_fixes", Value::Array(fixes.iter().map(|f| brief_fix(f, &limits)).collect())),
            ("hits", Value::Array(hits.iter().map(|h| brief_hit(h, &limits)).collect())),
            ("hot_files", json!(hot_files(&cards, &fixes, &all_hits, limits.files))),
        ]));
        if let Value::Object(map) = &mut brief {
            if let Some(scope) = meta.scope {
                map.insert("scope".into(), json!(scope.as_str()));
            }
            if meta.widened {
                map.insert("scope_widened".into(), json!(true));
            }
            if meta.scope_unverified {
                map.insert("scope_unverified".into(), json!(true));
            }
            if meta.fallback {
                map.insert("fallback".into(), json!(true));
            }
            if !meta.matched_projects.is_empty() {
                map.insert("matched_projects".into(), json!(meta.matched_projects));
            }
        }
        let size = compact_len(&brief);
        last = brief;
        if size <= max_bytes {
            break;
        }
    }
    cap_brief(last, max_bytes)
}

pub fn cap_brief(brief: Value, max_bytes: usize) -> Value {
    enforce_byte_cap_with(
        brief,
        max_bytes,
        &CapPolicy {
            droppable: &[
                ("hits", DropEnd::Back),
                ("error_fixes", DropEnd::Back),
                ("hot_files", DropEnd::Back),
                ("distilled", DropEnd::Back),
                ("matched_projects", DropEnd::Back),
            ],
            clippable: &["query", "project"],
            removable: &["matched_projects", "scope_unverified", "scope_widened", "fallback"],
            protected: &["compact", "project", "scope", "truncated"],
        },
    )
}

pub fn brief_requests(project: &str, distilled_query: &str, search_query: &str) -> (Value, Value, Value) {
    let distilled = json!({"query": distilled_query, "limit": 2, "project": project, "since": ""});
    let errors = json!({"query": search_query, "limit": 2, "project": project});
    let mut search = json!({"query": search_query, "limit": 8, "mode": "hybrid", "messages_only": true});
    if !project.is_empty() {
        search["project"] = json!(project);
    }
    (distilled, errors, search)
}
