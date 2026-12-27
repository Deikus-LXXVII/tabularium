use crate::secrets::{configured_secret, resolve_value};
use crate::compact::{self, BriefMeta, BriefScope};
use crate::config;
use crate::pyjson::{self, py_str};
use crate::resolution::Resolution;
use crate::server::cache::Lru;
use crate::server::config::Settings;
use crate::server::embedder::{Embedder, OnnxEmbedder};
use crate::server::intelligence::{self, ProjectScope};
use crate::server::resume::{self, ResumeRequest};
use crate::server::routing;
use crate::server::store::{Filters, MemoryStore, ThreadWindow};
use crate::server::worker::SyncWorker;
use crate::storage::now_secs;
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Map, Value};
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const LOOPBACK_HOSTS: [&str; 3] = ["127.0.0.1", "localhost", "::1"];
const MAX_BODY: usize = 1 << 20;

static STOP: AtomicBool = AtomicBool::new(false);

pub struct AppState {
    pub settings: Settings,
    pub store: Arc<MemoryStore>,
    pub embedder: Arc<dyn Embedder>,
    pub worker: Arc<SyncWorker>,
    pub started_at: f64,
    pub bearer_credential: String,
    intel_cache: Lru<String, Value>,
    search_cache: Lru<String, (u64, Value)>,
}

pub struct Reply {
    pub status: u16,
    pub body: Value,
    pub compact_json: bool,
}

fn reply(status: u16, body: Value) -> Reply {
    Reply { status, body, compact_json: false }
}

fn reply_compact(status: u16, body: Value) -> Reply {
    Reply { status, body, compact_json: true }
}

fn error(status: u16, message: &str) -> Reply {
    reply(status, json!({"error": message}))
}

pub fn load_server_token(data_dir: &Path) -> Result<String, String> {
    if let Some(configured) = configured_secret("TABULARIUM_TOKEN")? {
        return Ok(configured);
    }
    let candidates = [Some(data_dir.join("server.env")), data_dir.parent().map(|p| p.join("server.env")), Some(config::root().join("server.env"))];
    for candidate in candidates.into_iter().flatten() {
        let Ok(text) = std::fs::read_to_string(&candidate) else { continue };
        for line in text.lines() {
            if let Some(value) = line.trim().strip_prefix("TABULARIUM_TOKEN=") {
                let value = value.trim().trim_matches(|c| c == '\'' || c == '"');
                if !value.is_empty() {
                    return resolve_value(value);
                }
            }
        }
    }
    if cfg!(target_os = "macos") {
        return Ok(crate::client::resolve_memory_token(false));
    }
    Ok(String::new())
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    use sha2::{Digest, Sha256};
    let left = Sha256::digest(a);
    let right = Sha256::digest(b);
    let diff = left.iter().zip(right.iter()).fold(0u8, |acc, (x, y)| acc | (x ^ y));
    diff == 0 && a.len() == b.len()
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
}

fn host_only(raw: &str) -> String {
    let lowered = raw.trim().to_lowercase();
    if let Some(stripped) = lowered.strip_prefix('[') {
        return stripped.split(']').next().unwrap_or("").to_string();
    }
    match lowered.rsplit_once(':') {
        Some((host, _)) if !host.contains(':') => host.to_string(),
        _ => lowered,
    }
}

fn origin_host(origin: &str) -> String {
    let without_scheme = origin.split_once("://").map(|(_, rest)| rest).unwrap_or(origin);
    host_only(without_scheme.split('/').next().unwrap_or(""))
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'%' && idx + 2 < bytes.len() {
            let digits = std::str::from_utf8(&bytes[idx + 1..idx + 3]).unwrap_or("");
            if let Ok(value) = u8::from_str_radix(digits, 16) {
                out.push(value);
                idx += 3;
                continue;
            }
        }
        out.push(if bytes[idx] == b'+' { b' ' } else { bytes[idx] });
        idx += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn path_decode(raw: &str) -> String {
    percent_decode(&raw.replace('+', "%2B"))
}

fn parse_query(raw: &str) -> Map<String, Value> {
    let mut out = Map::new();
    for pair in raw.split('&').filter(|p| !p.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let key = percent_decode(key);
        if !out.contains_key(&key) {
            out.insert(key, json!(percent_decode(value)));
        }
    }
    out
}

fn flag(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => matches!(s.to_lowercase().as_str(), "1" | "true" | "yes"),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|v| v != 0.0),
        _ => false,
    }
}

fn int_param(value: Option<&Value>, default: i64) -> std::result::Result<i64, ()> {
    match value {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f.trunc() as i64)).ok_or(()),
        Some(Value::String(s)) => s.trim().parse().map_err(|_| ()),
        Some(Value::Bool(b)) => Ok(i64::from(*b)),
        _ => Err(()),
    }
}

fn text_param(body: &Map<String, Value>, key: &str) -> String {
    match body.get(key) {
        None | Some(Value::Null) => String::new(),
        Some(value) => py_str(value).trim().to_string(),
    }
}

fn elapsed_ms(started: Instant) -> Value {
    pyjson::float_value(pyjson::round_to(started.elapsed().as_secs_f64() * 1000.0, 1))
}

impl AppState {
    pub fn new(settings: Settings, store: Arc<MemoryStore>, embedder: Arc<dyn Embedder>, worker: Arc<SyncWorker>, bearer_credential: String) -> Self {
        Self {
            settings,
            store,
            embedder,
            worker,
            started_at: now_secs(),
            bearer_credential,
            intel_cache: Lru::new(64, Some(Duration::from_secs(300))),
            search_cache: Lru::new(128, Some(Duration::from_secs(60))),
        }
    }

    fn watermark(&self) -> String {
        self.store.get_meta("intelligence_max_seq").ok().flatten().unwrap_or_else(|| "0".into())
    }

    fn cache_stamp(&self) -> String {
        format!("{}:{}", self.worker.ingest_epoch(), self.watermark())
    }

    fn cached(&self, key: String, compute: impl FnOnce() -> Result<Value>) -> Result<Value> {
        if let Some(hit) = self.intel_cache.get(&key) {
            return Ok(hit);
        }
        let value = compute()?;
        self.intel_cache.put(key, value.clone());
        Ok(value)
    }

    fn projects(&self) -> Result<Value> {
        let key = format!("projects:{}", self.cache_stamp());
        let payload = self.cached(key, || Ok(json!({"projects": intelligence::get_project_passports(&self.store, 4)?})))?;
        let count = payload["projects"].as_array().map(Vec::len).unwrap_or(0);
        Ok(json!({"count": count, "projects": payload["projects"]}))
    }

    fn analytics(&self, days: i64) -> Result<Value> {
        self.cached(format!("analytics:{days}:{}", self.cache_stamp()), || intelligence::compute_model_analytics(&self.store, days))
    }

    fn routing_outcomes(&self, since_days: i64, project: &str) -> Result<Value> {
        let key = format!("routing:{since_days}:{project}:{}", self.cache_stamp());
        self.cached(key, || routing::compute_routing_outcomes(&self.store, since_days, project))
    }

    fn audit(&self, days: i64) -> Result<Value> {
        self.cached(format!("audit:{days}:{}", self.cache_stamp()), || intelligence::compute_weekly_audit(&self.store, days))
    }

    pub fn warm(&self) {
        let outcome = self.projects().and_then(|_| self.analytics(30)).and_then(|_| self.audit(7));
        if let Err(err) = outcome {
            println!("cache pre-warm error: {err}");
        }
    }

    fn check_host(&self, headers: &[(String, String)]) -> Option<Reply> {
        let raw = header(headers, "Host").unwrap_or("").trim();
        if raw.is_empty() {
            return None;
        }
        let host = host_only(raw);
        let mut allowed: Vec<String> = LOOPBACK_HOSTS.iter().map(|h| h.to_string()).collect();
        allowed.extend(self.settings.bind_hosts().into_iter().map(|h| h.to_lowercase()));
        if allowed.iter().any(|h| h == "0.0.0.0" || h == "::") || allowed.contains(&host) {
            return None;
        }
        if header(headers, "Origin").is_some() || self.bearer_credential.is_empty() {
            return Some(error(403, "forbidden host"));
        }
        None
    }

    fn check_origin(&self, method: &str, headers: &[(String, String)]) -> Option<Reply> {
        if method != "POST" {
            return None;
        }
        let origin = header(headers, "Origin")?.trim();
        if origin.is_empty() || origin == "null" && self.bearer_credential.is_empty() {
            return None;
        }
        let origin_name = origin_host(origin);
        let host = host_only(header(headers, "Host").unwrap_or(""));
        if !origin_name.is_empty() && (origin_name == host || LOOPBACK_HOSTS.contains(&origin_name.as_str())) {
            return None;
        }
        let extra = config::env_str("TABULARIUM_ALLOWED_ORIGINS");
        let permitted = extra.split(',').map(str::trim).filter(|o| !o.is_empty()).any(|allowed| {
            allowed == "*" || allowed.eq_ignore_ascii_case(origin) || origin_host(allowed) == origin_name
        });
        if permitted {
            None
        } else {
            Some(error(403, "forbidden origin"))
        }
    }

    fn check_auth(&self, method: &str, headers: &[(String, String)]) -> Option<Reply> {
        if let Some(rejected) = self.check_host(headers) {
            return Some(rejected);
        }
        if let Some(rejected) = self.check_origin(method, headers) {
            return Some(rejected);
        }
        if self.bearer_credential.is_empty() {
            return None;
        }
        let provided = header(headers, "Authorization").unwrap_or("");
        let expected = format!("Bearer {}", self.bearer_credential);
        if constant_time_eq(provided.as_bytes(), expected.as_bytes()) {
            None
        } else {
            Some(error(401, "unauthorized"))
        }
    }

    fn health(&self) -> Result<Value> {
        let mut worker = Value::Object(self.worker.status());
        if !self.bearer_credential.is_empty() {
            worker = json!({
                "state": worker["state"],
                "last_sync_at": worker["last_sync_at"],
                "pending_files": worker["pending_files"],
            });
        }
        Ok(json!({
            "status": "ok",
            "version": config::VERSION,
            "model": self.settings.model_name,
            "vector_dim": self.settings.vector_dim,
            "uptime_sec": pyjson::float_value(pyjson::round_to(now_secs() - self.started_at, 1)),
            "store": self.store.stats()?,
            "worker": worker,
            "features": ["compact", "brief", "failed_approaches", "lru_cache", "resume", "brief_scope", "thread_window"],
        }))
    }

    pub fn handle(&self, method: &str, url: &str, headers: &[(String, String)], body: &[u8]) -> Reply {
        match self.route(method, url, headers, body) {
            Ok(response) => response,
            Err(err) => error(500, &err.to_string()),
        }
    }

    fn route(&self, method: &str, url: &str, headers: &[(String, String)], body: &[u8]) -> Result<Reply> {
        let (path, query) = url.split_once('?').unwrap_or((url, ""));
        let qs = parse_query(query);
        match method {
            "GET" | "HEAD" => {
                if path == "/health" {
                    return Ok(reply(200, self.health()?));
                }
                if let Some(rejected) = self.check_auth(method, headers) {
                    return Ok(rejected);
                }
                self.route_get(path, &qs)
            }
            "POST" => {
                if let Some(rejected) = self.check_auth(method, headers) {
                    return Ok(rejected);
                }
                self.route_post(path, &qs, body)
            }
            _ => Ok(error(405, "method not allowed")),
        }
    }

    fn route_get(&self, path: &str, qs: &Map<String, Value>) -> Result<Reply> {
        let compact_mode = flag(qs.get("compact"));
        if let Some(raw_id) = path.strip_prefix("/thread/") {
            let thread_id = path_decode(raw_id).trim().to_string();
            if thread_id.is_empty() {
                return Ok(error(400, "thread_id required"));
            }
            let Ok(limit) = int_param(qs.get("limit"), 200) else { return Ok(error(400, "limit must be an integer")) };
            let limit = limit.clamp(1, 1000) as usize;
            let tail = flag(qs.get("tail"));
            let around_seq = match qs.get("around_seq") {
                None => None,
                Some(raw) => match int_param(Some(raw), 0) {
                    Ok(seq) => Some(seq),
                    Err(()) => return Ok(error(400, "around_seq must be an integer")),
                },
            };
            let (window, window_name) = match (tail, around_seq) {
                (true, Some(_)) => return Ok(error(400, "tail and around_seq are mutually exclusive")),
                (true, None) => (ThreadWindow::Tail, Some("tail")),
                (false, Some(seq)) => (ThreadWindow::Around(seq), Some("around_seq")),
                (false, None) => (ThreadWindow::Head, None),
            };
            let items = self.store.get_thread_window(&thread_id, limit, flag(qs.get("messages_only")), window)?;
            let mut payload = json!({"thread_id": thread_id, "count": items.len(), "chunks": items});
            if let Some(name) = window_name {
                payload["window"] = json!(name);
            }
            if compact_mode {
                let max_chars = int_param(qs.get("max_chars"), 900).unwrap_or(900).clamp(200, 4000) as usize;
                return Ok(reply(200, compact::compact_thread(&payload, max_chars)));
            }
            return Ok(reply(200, payload));
        }
        match path {
            "/distilled/projects" | "/projects" => {
                let payload = self.projects()?;
                Ok(reply(200, if compact_mode { compact::compact_projects(&payload) } else { payload }))
            }
            "/analytics/models" => {
                let Ok(days) = int_param(qs.get("days"), 30) else { return Ok(error(400, "days must be an integer")) };
                let payload = self.analytics(days.clamp(1, 365))?;
                Ok(reply(200, if compact_mode { compact::compact_analytics(&payload) } else { payload }))
            }
            "/analytics/routing" => {
                let Ok(since_days) = int_param(qs.get("since_days"), 30) else {
                    return Ok(error(400, "since_days must be an integer"));
                };
                let project = text_param(qs, "project");
                Ok(reply(200, self.routing_outcomes(since_days.clamp(1, 365), &project)?))
            }
            "/audit" => {
                let Ok(days) = int_param(qs.get("days"), 7) else { return Ok(error(400, "days must be an integer")) };
                let payload = self.audit(days.clamp(1, 90))?;
                Ok(reply(200, if compact_mode { compact::compact_audit(&payload) } else { payload }))
            }
            _ => Ok(error(404, "not found")),
        }
    }

    fn read_json(body: &[u8]) -> std::result::Result<Map<String, Value>, String> {
        if body.is_empty() {
            return Ok(Map::new());
        }
        if body.len() > MAX_BODY {
            return Err("request body too large".into());
        }
        match serde_json::from_slice::<Value>(body) {
            Ok(Value::Object(map)) => Ok(map),
            Ok(_) => Err("JSON body must be an object".into()),
            Err(err) => Err(err.to_string()),
        }
    }

    fn route_post(&self, path: &str, qs: &Map<String, Value>, raw: &[u8]) -> Result<Reply> {
        match path {
            "/sync" => {
                self.worker.trigger_sync();
                return Ok(reply(202, json!({"status": "sync_triggered", "worker": Value::Object(self.worker.status())})));
            }
            "/intelligence/refresh" => {
                let result = intelligence::refresh_intelligence(&self.store)?;
                self.intel_cache.invalidate();
                let mut out = Map::new();
                out.insert("status".into(), json!("ok"));
                if let Value::Object(map) = result {
                    out.extend(map);
                }
                return Ok(reply(200, Value::Object(out)));
            }
            "/distilled/search" | "/errors/search" | "/search" | "/brief" | "/resume" => {}
            _ => return Ok(error(404, "not found")),
        }
        let body = match Self::read_json(raw) {
            Ok(body) => body,
            Err(message) => return Ok(error(400, &message)),
        };
        let compact_mode = flag(body.get("compact")) || flag(qs.get("compact"));
        match path {
            "/distilled/search" => {
                let Ok(limit) = int_param(body.get("limit"), 8) else { return Ok(error(400, "limit must be an integer")) };
                let query = text_param(&body, "query");
                let started = Instant::now();
                let results = intelligence::search_distilled(
                    &self.store,
                    &query,
                    limit.clamp(1, 200) as usize,
                    &text_param(&body, "project"),
                    &text_param(&body, "since"),
                )?;
                let payload = json!({"query": query, "count": results.len(), "elapsed_ms": elapsed_ms(started), "results": results});
                Ok(reply(200, if compact_mode { compact::compact_distilled_cards(&payload) } else { payload }))
            }
            "/errors/search" => {
                let Ok(limit) = int_param(body.get("limit"), 6) else { return Ok(error(400, "limit must be an integer")) };
                let query = text_param(&body, "query");
                let started = Instant::now();
                let minimum_text = text_param(&body, "min_resolution");
                let minimum = match minimum_text.as_str() {
                    "" => None,
                    other => match Resolution::parse(other) {
                        Some(resolution) => Some(resolution),
                        None => return Ok(error(400, "min_resolution must be suggested, attempted, verified or regressed")),
                    },
                };
                let results = intelligence::search_error_fixes_filtered(
                    &self.store,
                    &query,
                    limit.clamp(1, 50) as usize,
                    &text_param(&body, "project"),
                    minimum,
                )?;
                let payload = json!({"query": query, "count": results.len(), "elapsed_ms": elapsed_ms(started), "results": results});
                if compact_mode {
                    let max_chars = int_param(body.get("max_chars"), 450).unwrap_or(450).clamp(120, 3000) as usize;
                    return Ok(reply(200, compact::compact_error_fixes(&payload, max_chars)));
                }
                Ok(reply(200, payload))
            }
            "/search" => self.search(&body, compact_mode),
            "/resume" => self.resume(&body),
            _ => self.brief(&body),
        }
    }

    fn run_search(&self, query: &str, mode: &str, limit: usize, filters: &Filters) -> Result<Value> {
        let key = pyjson::compact(&json!({
            "q": query, "m": mode, "l": limit, "mo": filters.messages_only, "p": filters.project, "md": filters.model,
            "pv": filters.provider, "pt": filters.project_titles, "k": filters.kind, "t": filters.tool_name, "th": filters.thread_id,
            "s": filters.since, "u": filters.until,
        }));
        let epoch = self.worker.ingest_epoch();
        if let Some((cached_epoch, results)) = self.search_cache.get(&key) {
            if cached_epoch == epoch {
                return Ok(results);
            }
        }
        let vector = if matches!(mode, "hybrid" | "vector") { Some(self.embedder.embed_query(query)?) } else { None };
        let results = Value::Array(self.store.search(query, vector.as_deref(), limit, mode, filters)?);
        self.search_cache.put(key, (epoch, results.clone()));
        Ok(results)
    }

    fn search(&self, body: &Map<String, Value>, compact_mode: bool) -> Result<Reply> {
        let query = match body.get("query") {
            Some(Value::String(text)) if !text.trim().is_empty() => text.trim().to_string(),
            _ => return Ok(error(400, "query must be a non-empty string")),
        };
        let mode = match body.get("mode") {
            None => "hybrid".to_string(),
            Some(Value::String(m)) if matches!(m.as_str(), "hybrid" | "vector" | "fts") => m.clone(),
            _ => return Ok(error(400, "invalid mode")),
        };
        let Ok(limit) = int_param(body.get("limit"), 10) else { return Ok(error(400, "limit must be an integer")) };
        let limit = limit.clamp(1, 100) as usize;
        let filters = Filters::from_body(body);
        let started = Instant::now();
        let results = self.run_search(&query, &mode, limit, &filters)?;
        let count = results.as_array().map(Vec::len).unwrap_or(0);
        let payload = json!({"query": query, "mode": mode, "count": count, "elapsed_ms": elapsed_ms(started), "results": results});
        if compact_mode {
            let max_chars = int_param(body.get("max_chars"), 600).unwrap_or(600).clamp(120, 4000) as usize;
            return Ok(reply(200, compact::compact_search(&payload, max_chars)));
        }
        Ok(reply(200, payload))
    }

    fn resume(&self, body: &Map<String, Value>) -> Result<Reply> {
        let project = text_param(body, "project");
        if project.is_empty() {
            return Ok(error(400, "project is required"));
        }
        let since_seq = match body.get("since_seq") {
            None | Some(Value::Null) => None,
            Some(raw) => match int_param(Some(raw), 0) {
                Ok(seq) if seq >= 0 => Some(seq),
                _ => return Ok(error(400, "since_seq must be a non-negative integer")),
            },
        };
        let Ok(limit) = int_param(body.get("limit"), resume::DEFAULT_ITEM_LIMIT as i64) else {
            return Ok(error(400, "limit must be an integer"));
        };
        let Ok(max_bytes) = int_param(body.get("max_bytes"), resume::DEFAULT_MAX_BYTES as i64) else {
            return Ok(error(400, "max_bytes must be an integer"));
        };
        let request = ResumeRequest {
            project,
            since_seq,
            thread_id: text_param(body, "thread_id"),
            limit: limit.clamp(1, resume::MAX_ITEM_LIMIT as i64) as usize,
            max_bytes: max_bytes.clamp(resume::MIN_MAX_BYTES as i64, resume::MAX_MAX_BYTES as i64) as usize,
            scan_limit: resume::MAX_SCANNED_ROWS,
        };
        Ok(reply_compact(200, resume::build_resume(&self.store, &request)?))
    }

    fn brief(&self, body: &Map<String, Value>) -> Result<Reply> {
        let project = text_param(body, "project");
        let query = text_param(body, "query");
        if project.is_empty() && query.is_empty() {
            return Ok(error(400, "query or project is required"));
        }
        let raw_scope = text_param(body, "scope");
        let scope = if raw_scope.is_empty() {
            BriefScope::default_for(&project)
        } else {
            match BriefScope::parse(&raw_scope) {
                Some(scope) => scope,
                None => return Ok(error(400, "scope must be project, global or project_then_global")),
            }
        };
        if project.is_empty() && scope != BriefScope::Global {
            return Ok(error(400, "project is required for this scope"));
        }
        let max_bytes = int_param(body.get("max_bytes"), compact::DEFAULT_BRIEF_BYTES as i64).unwrap_or(1000).clamp(400, 4000) as usize;
        let search_query = if query.is_empty() { project.clone() } else { query.clone() };
        let started = Instant::now();
        let titles = if scope == BriefScope::Global || project.is_empty() { None } else { Some(self.store.matching_projects(&project)?) };
        let project_scope = match &titles {
            Some(found) => ProjectScope::Titles(found),
            None => ProjectScope::Contains(""),
        };
        let matched_projects: Vec<String> = match &titles {
            Some(found) if found.len() != 1 || found[0] != project => found.clone(),
            _ => Vec::new(),
        };
        let mut distilled = intelligence::search_distilled_scoped(&self.store, &query, 2, project_scope, "")?;
        let mut errors = intelligence::search_error_fixes_scoped(&self.store, &search_query, 2, project_scope)?;
        let project_filters = Filters { messages_only: true, project_titles: titles.clone(), ..Default::default() };
        let mut hits = self.run_search(&search_query, "hybrid", 8, &project_filters)?;
        let mut widened = false;
        if scope == BriefScope::ProjectThenGlobal {
            if distilled.is_empty() {
                distilled = intelligence::search_distilled_scoped(&self.store, &query, 2, ProjectScope::Contains(""), "")?;
                widened |= !distilled.is_empty();
            }
            if errors.is_empty() {
                errors = intelligence::search_error_fixes_scoped(&self.store, &search_query, 2, ProjectScope::Contains(""))?;
                widened |= !errors.is_empty();
            }
            if hits.as_array().is_some_and(Vec::is_empty) {
                hits = self.run_search(&search_query, "hybrid", 8, &Filters { messages_only: true, ..Default::default() })?;
                widened |= hits.as_array().is_some_and(|found| !found.is_empty());
            }
        }
        let distilled = json!({"results": distilled});
        let errors = json!({"results": errors});
        let search = json!({"results": hits});
        if flag(body.get("verbose")) {
            let mut full = json!({"project": project, "query": query, "scope": scope.as_str(), "distilled": distilled, "error_fixes": errors, "search": search});
            if widened {
                full["scope_widened"] = json!(true);
            }
            if !matched_projects.is_empty() {
                full["matched_projects"] = json!(matched_projects);
            }
            return Ok(reply_compact(200, full));
        }
        let meta = BriefMeta { scope: Some(scope), widened, matched_projects, ..BriefMeta::default() };
        let mut brief = compact::build_brief_scoped(&project, &query, &distilled, &errors, &search, max_bytes, meta);
        if flag(body.get("timing")) {
            brief["elapsed_ms"] = elapsed_ms(started);
            brief = compact::cap_brief(brief, max_bytes);
        }
        Ok(reply_compact(200, brief))
    }
}

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

fn install_signal_handlers() {
    let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
    unsafe {
        libc::signal(libc::SIGTERM, handler);
        libc::signal(libc::SIGINT, handler);
    }
}

fn bind_address(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn respond(request: tiny_http::Request, state: &AppState) {
    let mut request = request;
    let method = request.method().as_str().to_uppercase();
    let url = request.url().to_string();
    let headers: Vec<(String, String)> =
        request.headers().iter().map(|h| (h.field.as_str().as_str().to_string(), h.value.as_str().to_string())).collect();
    let mut body = Vec::new();
    let too_large = request.body_length().is_some_and(|len| len > MAX_BODY);
    let response = if too_large {
        error(400, "request body too large")
    } else {
        let _ = request.as_reader().take(MAX_BODY as u64 + 1).read_to_end(&mut body);
        state.handle(&method, &url, &headers, &body)
    };
    let remote = request.remote_addr().map(|a| a.ip().to_string()).unwrap_or_default();
    let path = url.split('?').next().unwrap_or("");
    println!("{} {remote} \"{method} {path}\" {}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"), response.status);
    let text = if response.compact_json { pyjson::compact(&response.body) } else { pyjson::spaced(&response.body) };
    let mut out = tiny_http::Response::from_string(text).with_status_code(response.status);
    if let Ok(content_type) = tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"application/json; charset=utf-8"[..]) {
        out = out.with_header(content_type);
    }
    let _ = request.respond(out);
}

pub fn serve(state: Arc<AppState>, address: &str, threads: usize) -> Result<(Arc<tiny_http::Server>, Vec<std::thread::JoinHandle<()>>)> {
    let server = Arc::new(tiny_http::Server::http(address).map_err(|err| anyhow!("bind {address}: {err}"))?);
    let mut handles = Vec::new();
    for _ in 0..threads.max(1) {
        let server = Arc::clone(&server);
        let state = Arc::clone(&state);
        handles.push(std::thread::spawn(move || {
            while !STOP.load(Ordering::SeqCst) {
                match server.recv_timeout(Duration::from_millis(500)) {
                    Ok(Some(request)) => respond(request, &state),
                    Ok(None) => {}
                    Err(_) => break,
                }
            }
        }));
    }
    Ok((server, handles))
}

pub fn request_stop() {
    STOP.store(true, Ordering::SeqCst);
}

pub fn run_server() -> Result<()> {
    let settings = Settings::from_env();
    let token = load_server_token(&settings.data_dir)
        .map_err(|message| anyhow!("Refusing to start without the configured TABULARIUM_TOKEN: {message}"))?;
    let hosts = settings.bind_hosts();
    let allow_unauth = config::env_flag("TABULARIUM_ALLOW_UNAUTH_REMOTE", false);
    if token.is_empty() && hosts.iter().any(|h| !LOOPBACK_HOSTS.contains(&h.as_str())) && !allow_unauth {
        bail!("Refusing to bind non-loopback address without TABULARIUM_TOKEN. Set TABULARIUM_TOKEN or pass TABULARIUM_ALLOW_UNAUTH_REMOTE=1.");
    }
    let store = Arc::new(MemoryStore::open(&settings.db_path(), &settings.index_path(), settings.vector_dim, settings.concurrent_searches())?);
    let embedder: Arc<dyn Embedder> = Arc::new(OnnxEmbedder::new(&settings));
    let worker = SyncWorker::new(settings.clone(), Arc::clone(&store), Arc::clone(&embedder));
    let state = Arc::new(AppState::new(settings.clone(), Arc::clone(&store), embedder, Arc::clone(&worker), token));
    install_signal_handlers();
    let mut servers = Vec::new();
    let mut handles = Vec::new();
    for host in &hosts {
        let (server, threads) = serve(Arc::clone(&state), &bind_address(host, settings.bind_port), settings.http_threads)?;
        servers.push(server);
        handles.extend(threads);
    }
    let worker_handle = worker.start();
    let warm_state = Arc::clone(&state);
    std::thread::spawn(move || warm_state.warm());
    let bound: Vec<String> = hosts.iter().map(|h| format!("http://{}", bind_address(h, settings.bind_port))).collect();
    let mode = if settings.rclone_remote.is_empty() {
        format!("local={}", settings.chunks_dir().display())
    } else {
        format!("rclone={}", settings.rclone_remote)
    };
    println!("tabularium-server {} listening on {} ({mode}) model={}", config::VERSION, bound.join(", "), settings.model_name);
    for handle in handles {
        let _ = handle.join();
    }
    for server in servers {
        server.unblock();
    }
    worker.stop();
    let _ = worker_handle.join();
    store.close()?;
    Ok(())
}
