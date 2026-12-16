use crate::client::{self, CallError};
use crate::compact::{self, BriefMeta, BriefScope};
use crate::config;
use crate::pyjson::{self, truthy};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Map, Value};
use std::io::{BufRead, Write};

pub const DEFAULT_PROTOCOL_VERSION: &str = "2024-11-05";

pub fn tools() -> Value {
    json!([
        {
            "name": "memory_search",
            "description": "Hybrid vector+FTS5 search over archived sessions. Use messages_only=true for conclusions; mode='fts' for exact symbols.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string"},
                    "limit": {"type": "integer", "default": 6, "minimum": 1, "maximum": 30},
                    "mode": {"type": "string", "enum": ["hybrid", "vector", "fts"], "default": "hybrid"},
                    "messages_only": {"type": "boolean", "default": false},
                    "project": {"type": "string"},
                    "model": {"type": "string"},
                    "provider": {"type": "string"},
                    "kind": {"type": "string"},
                    "tool_name": {"type": "string"},
                    "thread_id": {"type": "string"},
                    "since": {"type": "string"},
                    "until": {"type": "string"},
                    "max_chars": {"type": "integer", "default": 600, "minimum": 120, "maximum": 4000},
                    "verbose": {"type": "boolean", "default": false}
                },
                "required": ["query"]
            }
        },
        {
            "name": "memory_thread",
            "description": "Chronological chunks for a thread_id or prefix (default messages_only=true).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "thread_id": {"type": "string"},
                    "limit": {"type": "integer", "default": 30, "minimum": 1, "maximum": 200},
                    "messages_only": {"type": "boolean", "default": true},
                    "tail": {"type": "boolean", "default": false, "description": "Return the last `limit` chunks instead of the first."},
                    "around_seq": {"type": "integer", "description": "Return `limit` chunks centered on this chunk seq."},
                    "max_chars": {"type": "integer", "default": 900, "minimum": 200, "maximum": 4000},
                    "verbose": {"type": "boolean", "default": false}
                },
                "required": ["thread_id"]
            }
        },
        {
            "name": "memory_status",
            "description": "Health, index progress, and vector count of Tabularium.",
            "inputSchema": {"type": "object", "properties": {}}
        },
        {
            "name": "memory_distilled",
            "description": "Search distilled thread cards (goal, decisions, outcomes, failed approaches, files), or omit query for compact project passports.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "default": ""},
                    "project": {"type": "string"},
                    "since": {"type": "string"},
                    "limit": {"type": "integer", "default": 5, "minimum": 1, "maximum": 20},
                    "verbose": {"type": "boolean", "default": false}
                }
            }
        },
        {
            "name": "memory_error_fix",
            "description": "Search past (error -> fix) pairs. Each fix carries resolution (verified > attempted > suggested; regressed last, with a warning), confidence and evidence showing whether the same check passed afterwards.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string"},
                    "project": {"type": "string"},
                    "min_resolution": {
                        "type": "string",
                        "enum": ["suggested", "attempted", "verified", "regressed"],
                        "description": "Hide fixes weaker than this level. Regressed fixes appear only when unset or set to regressed."
                    },
                    "limit": {"type": "integer", "default": 5, "minimum": 1, "maximum": 15},
                    "max_chars": {"type": "integer", "default": 450, "minimum": 120, "maximum": 3000},
                    "verbose": {"type": "boolean", "default": false}
                },
                "required": ["query"]
            }
        },
        {
            "name": "memory_analytics",
            "description": "Model benchmark and routing telemetry across projects.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "days": {"type": "integer", "default": 30, "minimum": 1, "maximum": 365},
                    "verbose": {"type": "boolean", "default": false}
                }
            }
        },
        {
            "name": "memory_routing_outcomes",
            "description": "How delegated work turned out per role, provider and model: accepted, rework_required, rejected, infrastructure_failure and unknown counts plus median duration. Aggregates only, no prompt text.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "since_days": {"type": "integer", "default": 30, "minimum": 1, "maximum": 365},
                    "project": {"type": "string", "description": "Limit to one project; names appear in the result only when given."}
                }
            }
        },
        {
            "name": "memory_audit",
            "description": "Automated compliance and recurring-failure audit for the last N days.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "days": {"type": "integer", "default": 7, "minimum": 1, "maximum": 90},
                    "verbose": {"type": "boolean", "default": false}
                }
            }
        },
        {
            "name": "memory_brief",
            "description": "One-call project briefing (~1 KB): top distilled cards with failed approaches, error fixes, message hits, and hot files. Give project, query, or both. Hits stay inside the project unless scope allows widening.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": {"type": "string", "default": ""},
                    "query": {"type": "string"},
                    "scope": {"type": "string", "enum": ["project", "global", "project_then_global"], "description": "Default: project when project is given, otherwise global. A widened result carries scope_widened=true."},
                    "max_bytes": {"type": "integer", "default": 1000, "minimum": 400, "maximum": 4000},
                    "verbose": {"type": "boolean", "default": false}
                }
            }
        },
        {
            "name": "memory_resume",
            "description": "What happened in a project since the last checkpoint: decisions, completed work, open items, failed approaches, changed files and active threads, each with its evidence level. Pass the previous next_seq as since_seq to resume incrementally; without it the last 48 h of project activity are covered.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "project": {"type": "string"},
                    "since_seq": {"type": "integer", "minimum": 0},
                    "thread_id": {"type": "string"},
                    "limit": {"type": "integer", "default": 10, "minimum": 1, "maximum": 50},
                    "max_bytes": {"type": "integer", "default": 6000, "minimum": 600, "maximum": 32000}
                },
                "required": ["project"]
            }
        }
    ])
}

pub fn server_url() -> String {
    config::default_memory_url()
}

fn int_arg(args: &Map<String, Value>, key: &str, default: i64) -> Result<i64> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|f| f.trunc() as i64))
            .ok_or_else(|| anyhow!("{key} must be an integer")),
        Some(Value::String(text)) => text.trim().parse().map_err(|_| anyhow!("invalid literal for int(): '{text}'")),
        Some(Value::Bool(flag)) => Ok(i64::from(*flag)),
        Some(_) => bail!("{key} must be an integer"),
    }
}

fn str_arg(args: &Map<String, Value>, key: &str) -> String {
    match args.get(key) {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.trim().to_string(),
        Some(other) => pyjson::py_str(other).trim().to_string(),
    }
}

fn bool_arg(args: &Map<String, Value>, key: &str, default: bool) -> bool {
    args.get(key).map(truthy).unwrap_or(default)
}

fn text_result(data: &Value) -> Value {
    json!({"content": [{"type": "text", "text": pyjson::compact(data)}]})
}

fn compact_or(raw: std::result::Result<Value, CallError>, verbose: bool, fallback: impl FnOnce(&Value) -> Value) -> Result<Value> {
    let data = raw?;
    if verbose || compact::is_marked(&data) {
        return Ok(data);
    }
    Ok(fallback(&data))
}

pub fn call_tool(name: &str, args: &Map<String, Value>) -> Result<Value> {
    call_tool_at(&server_url(), name, args)
}

pub fn call_tool_at(url: &str, name: &str, args: &Map<String, Value>) -> Result<Value> {
    let url = url.to_string();
    let verbose = bool_arg(args, "verbose", false);
    let compact_query = if verbose { String::new() } else { "&compact=1".to_string() };
    let data = match name {
        "memory_search" => {
            let query = match args.get("query") {
                Some(Value::String(text)) => text.clone(),
                Some(other) => pyjson::py_str(other),
                None => bail!("KeyError: 'query'"),
            };
            let mut filters = Map::new();
            for key in ["project", "model", "provider", "kind", "tool_name", "thread_id", "since", "until"] {
                if let Some(value) = args.get(key).filter(|v| truthy(v)) {
                    filters.insert(key.into(), value.clone());
                }
            }
            if bool_arg(args, "messages_only", false) {
                filters.insert("messages_only".into(), json!(true));
            }
            let max_chars = int_arg(args, "max_chars", 600)?.clamp(120, 4000) as usize;
            if !verbose {
                filters.insert("max_chars".into(), json!(max_chars));
            }
            let mode = args.get("mode").and_then(Value::as_str).unwrap_or("hybrid");
            let payload = client::search_payload(&query, int_arg(args, "limit", 6)?, mode, &filters, !verbose);
            compact_or(client::memory_search(&url, &payload), verbose, |d| compact::compact_search(d, max_chars))?
        }
        "memory_thread" => {
            let thread_id = match args.get("thread_id") {
                Some(Value::String(text)) => text.clone(),
                Some(other) => pyjson::py_str(other),
                None => bail!("KeyError: 'thread_id'"),
            };
            let max_chars = int_arg(args, "max_chars", 900)?.clamp(200, 4000) as usize;
            let mut extra = if verbose { String::new() } else { format!("&compact=1&max_chars={max_chars}") };
            let tail = bool_arg(args, "tail", false);
            let around_seq = match args.get("around_seq") {
                None | Some(Value::Null) => None,
                Some(_) => Some(int_arg(args, "around_seq", 0)?),
            };
            let expected_window = match (tail, around_seq) {
                (true, Some(_)) => bail!("tail and around_seq are mutually exclusive"),
                (true, None) => {
                    extra.push_str("&tail=1");
                    Some("tail")
                }
                (false, Some(seq)) => {
                    extra.push_str(&format!("&around_seq={seq}"));
                    Some("around_seq")
                }
                (false, None) => None,
            };
            let raw = client::memory_thread(
                &url,
                &thread_id,
                int_arg(args, "limit", 30)?,
                bool_arg(args, "messages_only", true),
                &extra,
            )?;
            if let Some(window) = expected_window {
                if raw.get("window").and_then(Value::as_str) != Some(window) {
                    bail!("server does not support {window} for memory_thread; upgrade tabularium-server");
                }
            }
            compact_or(Ok(raw), verbose, |d| compact::compact_thread(d, max_chars))?
        }
        "memory_status" => client::memory_health(&url, 10)?,
        "memory_distilled" => {
            let query = str_arg(args, "query");
            let project = str_arg(args, "project");
            let since = str_arg(args, "since");
            if query.is_empty() && project.is_empty() && since.is_empty() {
                compact_or(client::memory_projects(&url, &compact_query), verbose, compact::compact_projects)?
            } else {
                let mut payload = json!({
                    "query": query,
                    "limit": int_arg(args, "limit", 5)?,
                    "project": project,
                    "since": since,
                });
                if !verbose {
                    payload["compact"] = json!(true);
                }
                compact_or(client::memory_distilled(&url, &payload), verbose, compact::compact_distilled_cards)?
            }
        }
        "memory_error_fix" => {
            let max_chars = int_arg(args, "max_chars", 450)?.clamp(120, 3000) as usize;
            let mut payload = json!({
                "query": str_arg(args, "query"),
                "limit": int_arg(args, "limit", 5)?,
                "project": str_arg(args, "project"),
            });
            let min_resolution = str_arg(args, "min_resolution");
            if !min_resolution.is_empty() {
                payload["min_resolution"] = json!(min_resolution);
            }
            if !verbose {
                payload["compact"] = json!(true);
                payload["max_chars"] = json!(max_chars);
            }
            compact_or(client::memory_error_fix(&url, &payload), verbose, |d| compact::compact_error_fixes(d, max_chars))?
        }
        "memory_analytics" => compact_or(
            client::memory_analytics(&url, int_arg(args, "days", 30)?, &compact_query),
            verbose,
            compact::compact_analytics,
        )?,
        "memory_routing_outcomes" => {
            client::memory_routing_outcomes(&url, int_arg(args, "since_days", 30)?, &str_arg(args, "project"))?
        }
        "memory_audit" => compact_or(
            client::memory_audit(&url, int_arg(args, "days", 7)?, &compact_query),
            verbose,
            compact::compact_audit,
        )?,
        "memory_brief" => brief(&url, args)?,
        "memory_resume" => resume(&url, args)?,
        other => bail!("ValueError: unknown tool: {other}"),
    };
    Ok(text_result(&data))
}

fn brief(url: &str, args: &Map<String, Value>) -> Result<Value> {
    let project = str_arg(args, "project");
    let query = str_arg(args, "query");
    if query.is_empty() && project.is_empty() {
        bail!("query or project is required");
    }
    let scope = match str_arg(args, "scope") {
        raw if raw.is_empty() => BriefScope::default_for(&project),
        raw => BriefScope::parse(&raw).ok_or_else(|| anyhow!("scope must be project, global or project_then_global"))?,
    };
    if project.is_empty() && scope != BriefScope::Global {
        bail!("project is required for scope {}", scope.as_str());
    }
    let max_bytes = int_arg(args, "max_bytes", compact::DEFAULT_BRIEF_BYTES as i64)?.clamp(400, 4000) as usize;
    let verbose = bool_arg(args, "verbose", false);
    let payload = json!({"project": project, "query": query, "scope": scope.as_str(), "max_bytes": max_bytes, "verbose": verbose});
    match client::memory_brief(url, &payload) {
        Ok(data) => Ok(mark_unverified_scope(data, max_bytes, verbose)),
        Err(CallError::Http(err)) if err.status == 404 || err.status == 405 => brief_fallback(url, &project, &query, max_bytes, scope),
        Err(err) => Err(err.into()),
    }
}

fn mark_unverified_scope(mut data: Value, max_bytes: usize, verbose: bool) -> Value {
    let Value::Object(map) = &mut data else { return data };
    if map.contains_key("scope") {
        return data;
    }
    map.insert("scope_unverified".into(), json!(true));
    if verbose || !compact::is_marked(&data) {
        return data;
    }
    compact::cap_brief(data, max_bytes)
}

fn has_results(response: &Value) -> bool {
    response.get("results").and_then(Value::as_array).is_some_and(|found| !found.is_empty())
}

fn brief_fallback(url: &str, project: &str, query: &str, max_bytes: usize, scope: BriefScope) -> Result<Value> {
    let search_query = if query.is_empty() { project } else { query };
    let scoped_project = if scope == BriefScope::Global { "" } else { project };
    let (distilled_req, errors_req, search_req) = compact::brief_requests(scoped_project, query, search_query);
    let mut distilled = client::memory_distilled(url, &distilled_req).unwrap_or_else(|_| json!({"results": []}));
    let mut errors = client::memory_error_fix(url, &errors_req).unwrap_or_else(|_| json!({"results": []}));
    let mut search = client::memory_search(url, &search_req)?;
    let mut widened = false;
    if scope == BriefScope::ProjectThenGlobal {
        let (global_distilled_req, global_errors_req, global_search_req) = compact::brief_requests("", query, search_query);
        if !has_results(&distilled) {
            let global = client::memory_distilled(url, &global_distilled_req).unwrap_or_else(|_| json!({"results": []}));
            if has_results(&global) {
                distilled = global;
                widened = true;
            }
        }
        if !has_results(&errors) {
            let global = client::memory_error_fix(url, &global_errors_req).unwrap_or_else(|_| json!({"results": []}));
            if has_results(&global) {
                errors = global;
                widened = true;
            }
        }
        if !has_results(&search) {
            let global = client::memory_search(url, &global_search_req)?;
            if has_results(&global) {
                search = global;
                widened = true;
            }
        }
    }
    let meta = BriefMeta {
        scope: Some(scope),
        widened,
        fallback: true,
        scope_unverified: scope != BriefScope::Global && !project.is_empty(),
        matched_projects: Vec::new(),
    };
    Ok(compact::build_brief_scoped(project, query, &distilled, &errors, &search, max_bytes, meta))
}

fn resume(url: &str, args: &Map<String, Value>) -> Result<Value> {
    let project = str_arg(args, "project");
    if project.is_empty() {
        bail!("project is required");
    }
    let mut payload = Map::new();
    payload.insert("project".into(), json!(project));
    if matches!(args.get("since_seq"), Some(value) if !value.is_null()) {
        payload.insert("since_seq".into(), json!(int_arg(args, "since_seq", 0)?));
    }
    let thread_id = str_arg(args, "thread_id");
    if !thread_id.is_empty() {
        payload.insert("thread_id".into(), json!(thread_id));
    }
    for key in ["limit", "max_bytes"] {
        if matches!(args.get(key), Some(value) if !value.is_null()) {
            payload.insert(key.into(), json!(int_arg(args, key, 0)?));
        }
    }
    match client::memory_resume(url, &Value::Object(payload)) {
        Ok(data) => Ok(data),
        Err(CallError::Http(err)) if err.status == 404 || err.status == 405 => {
            bail!("server does not support memory_resume; upgrade tabularium-server")
        }
        Err(err) => Err(err.into()),
    }
}

fn error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

pub fn handle_request(msg: &Value) -> Option<Value> {
    let Some(obj) = msg.as_object() else { return Some(error(Value::Null, -32600, "Invalid Request")) };
    let method = obj.get("method").and_then(Value::as_str).unwrap_or("");
    let id = obj.get("id").cloned().unwrap_or(Value::Null);
    let params = obj.get("params");
    match method {
        "notifications/initialized" => None,
        "ping" => Some(json!({"jsonrpc": "2.0", "id": id, "result": {}})),
        "initialize" => {
            if params.is_some_and(|p| !p.is_null() && !p.is_object()) {
                return Some(error(id, -32602, "Invalid params"));
            }
            let requested = params
                .and_then(|p| p.get("protocolVersion"))
                .filter(|v| truthy(v))
                .cloned()
                .unwrap_or_else(|| json!(DEFAULT_PROTOCOL_VERSION));
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": requested,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "tabularium", "version": config::VERSION},
                },
            }))
        }
        "tools/list" => Some(json!({"jsonrpc": "2.0", "id": id, "result": {"tools": tools()}})),
        "tools/call" => {
            if params.is_some_and(|p| !p.is_null() && !p.is_object()) {
                return Some(error(id, -32602, "Invalid params"));
            }
            let empty = Map::new();
            let params = params.and_then(Value::as_object).unwrap_or(&empty);
            let outcome = (|| -> Result<Value> {
                let args = match params.get("arguments") {
                    None | Some(Value::Null) => Map::new(),
                    Some(Value::Object(map)) => map.clone(),
                    Some(_) => bail!("ValueError: arguments must be a JSON object"),
                };
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                call_tool(name, &args)
            })();
            Some(match outcome {
                Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
                Err(err) => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {"content": [{"type": "text", "text": format!("Error: {err}")}], "isError": true},
                }),
            })
        }
        _ => {
            if id.is_null() {
                None
            } else {
                Some(error(id, -32601, &format!("Method not found: {method}")))
            }
        }
    }
}

pub fn serve_stdio() -> Result<()> {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    for line in stdin.lock().lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else { continue };
        if let Some(response) = handle_request(&msg) {
            out.write_all(pyjson::spaced(&response).as_bytes())?;
            out.write_all(b"\n")?;
            out.flush()?;
        }
    }
    Ok(())
}
