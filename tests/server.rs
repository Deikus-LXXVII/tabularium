#![cfg(feature = "server")]

use serde_json::{json, Map, Value};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use tabularium::server::config::Settings;
use tabularium::server::embedder::Embedder;
use tabularium::server::http::{self, AppState};
use tabularium::server::intelligence;
use tabularium::server::store::MemoryStore;
use tabularium::server::worker::SyncWorker;
use tabularium::zstd_compat;

struct DummyEmbedder {
    dim: usize,
}

impl DummyEmbedder {
    fn vector(&self, text: &str) -> Vec<f32> {
        let mut out = vec![0f32; self.dim];
        for (idx, byte) in text.bytes().enumerate() {
            out[idx % self.dim] += f32::from(byte % 31) + 1.0;
        }
        tabularium::server::embedder::truncate_and_normalize(out, self.dim)
    }
}

impl Embedder for DummyEmbedder {
    fn embed_passages(&self, records: &[Map<String, Value>]) -> anyhow::Result<Vec<Vec<f32>>> {
        Ok(records.iter().map(|r| self.vector(r.get("text").and_then(Value::as_str).unwrap_or(""))).collect())
    }

    fn embed_query(&self, query: &str) -> anyhow::Result<Vec<f32>> {
        Ok(self.vector(query))
    }
}

struct Fixture {
    _tmp: tempfile::TempDir,
    settings: Settings,
    store: Arc<MemoryStore>,
    embedder: Arc<dyn Embedder>,
}

fn fixture() -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let chunks = tmp.path().join("sync/chunks");
    std::fs::create_dir_all(&chunks).unwrap();
    let mut settings = Settings::from_env();
    settings.data_dir = tmp.path().join("server");
    settings.chunks_dir_override = Some(chunks);
    settings.vector_dim = 16;
    settings.rclone_remote = String::new();
    settings.bind_host = "127.0.0.1".into();
    let store = Arc::new(MemoryStore::open(&settings.db_path(), &settings.index_path(), 16).unwrap());
    Fixture { _tmp: tmp, settings, store, embedder: Arc::new(DummyEmbedder { dim: 16 }) }
}

fn write_segment(settings: &Settings, records: &[Value]) {
    let dir = settings.chunks_dir().join("gen-20260101T000000Z-000001/2026-01-01");
    std::fs::create_dir_all(&dir).unwrap();
    let body: String = records.iter().map(|r| r.to_string()).collect::<Vec<_>>().join("\n");
    std::fs::write(dir.join("chunks-00001.jsonl.zst"), zstd_compat::compress(body.as_bytes(), 3).unwrap()).unwrap();
}

fn demo_records() -> Vec<Value> {
    vec![
        json!({"seq": 1, "chunk_id": "msg:1", "content_sha256": "h1", "kind": "user_message", "thread_id": "thr-1",
               "project_title": "DemoApp", "run_id": "run-1", "provider": "demo", "model": "demo-model",
               "text": "Fix HTTP 429 error with key sk-ant-api03-1234567890abcdef1234567890", "created_at": "2026-01-01T10:00:00Z"}),
        json!({"seq": 2, "chunk_id": "act:2", "content_sha256": "h2", "kind": "command_execution", "thread_id": "thr-1",
               "project_title": "DemoApp", "run_id": "run-1", "provider": "demo", "model": "demo-model", "tool_name": "command_execution",
               "status": "failed", "text": "[command_execution] (failed)\nInput: curl https://api.example.com\nOutput: HTTP 429 Too Many Requests",
               "created_at": "2026-01-01T10:01:00Z", "file_paths": ["client.py"]}),
        json!({"seq": 3, "chunk_id": "msg:3", "content_sha256": "h3", "kind": "assistant_message", "thread_id": "thr-1",
               "project_title": "DemoApp", "run_id": "run-1", "provider": "demo", "model": "demo-model",
               "text": "The retry loop without jitter didn't work and kept hitting limits. Fixed the HTTP 429 rate limit by adding exponential backoff and request batching in client.py.",
               "created_at": "2026-01-01T10:02:00Z"}),
    ]
}

fn ingest(fx: &Fixture) -> Arc<SyncWorker> {
    write_segment(&fx.settings, &demo_records());
    let worker = SyncWorker::new(fx.settings.clone(), Arc::clone(&fx.store), Arc::clone(&fx.embedder));
    let result = worker.ingest_once(true).unwrap();
    assert_eq!(result["embedded"], 3);
    worker
}

fn state(fx: &Fixture, worker: Arc<SyncWorker>, token: &str) -> AppState {
    AppState::new(fx.settings.clone(), Arc::clone(&fx.store), Arc::clone(&fx.embedder), worker, token.to_string())
}

fn auth() -> Vec<(String, String)> {
    vec![("Authorization".into(), "Bearer secret-tok".into()), ("Host".into(), "127.0.0.1:8742".into())]
}

fn post(app: &AppState, path: &str, body: Value) -> (u16, Value) {
    let reply = app.handle("POST", path, &auth(), body.to_string().as_bytes());
    (reply.status, reply.body)
}

fn get(app: &AppState, path: &str) -> (u16, Value) {
    let reply = app.handle("GET", path, &auth(), b"");
    (reply.status, reply.body)
}

#[test]
fn worker_ingest_redacts_and_extracts_error_fixes_and_failed_approaches() {
    let fx = fixture();
    ingest(&fx);
    let stored = fx.store.get_thread("thr-1", 200, true).unwrap();
    assert_eq!(stored.len(), 2);
    let first = stored[0]["text"].as_str().unwrap();
    assert!(!first.contains("sk-ant-api03"));
    assert!(first.contains("[REDACTED:ANTHROPIC_KEY]"));
    let fixes = intelligence::search_error_fixes(&fx.store, "HTTP 429", 6, "").unwrap();
    assert_eq!(fixes.len(), 1);
    assert!(fixes[0]["fix"].as_str().unwrap().contains("backoff"));
    let cards = intelligence::search_distilled(&fx.store, "429", 5, "", "").unwrap();
    assert_eq!(cards.len(), 1);
    let failed = cards[0]["failed_approaches"].as_array().unwrap();
    assert_eq!(failed.len(), 1);
    assert!(failed[0].as_str().unwrap().contains("didn't work"));
    let hits = fx.store.search("rate limit backoff", Some(&fx.embedder.embed_query("rate limit backoff").unwrap()), 5, "hybrid", &Default::default()).unwrap();
    assert!(!hits.is_empty());
    assert!(hits[0]["score"].as_f64().unwrap() > 0.0);
}

#[test]
fn http_api_auth_compact_modes_and_brief() {
    let fx = fixture();
    let worker = ingest(&fx);
    let app = state(&fx, worker, "secret-tok");
    let health = app.handle("GET", "/health", &[], b"");
    assert_eq!(health.status, 200);
    assert_eq!(health.body["store"]["chunks"], 3);
    assert_eq!(app.handle("GET", "/distilled/projects", &[], b"").status, 401);
    let wrong = app.handle("GET", "/projects", &[("Authorization".into(), "Bearer nope".into())], b"");
    assert_eq!(wrong.status, 401);

    let (status, projects) = get(&app, "/distilled/projects");
    assert_eq!(status, 200);
    assert_eq!(projects["count"], 1);
    assert_eq!(projects["projects"][0]["project"], "DemoApp");
    let (_, alias) = get(&app, "/projects?compact=1");
    assert_eq!(alias["compact"], true);
    assert_eq!(alias["projects"][0]["project"], "DemoApp");

    let (status, full) = post(&app, "/search", json!({"query": "HTTP 429", "mode": "fts"}));
    assert_eq!(status, 200);
    assert!(full["results"][0].get("chunk_id").is_some());
    let (_, compact) = post(&app, "/search", json!({"query": "HTTP 429", "mode": "fts", "compact": true, "max_chars": 120}));
    assert_eq!(compact["compact"], true);
    assert!(compact["results"][0].get("chunk_id").is_none());
    assert!(compact["results"][0]["text"].as_str().unwrap().chars().count() <= 121);
    assert_eq!(post(&app, "/search", json!({"query": "  "})).0, 400);
    assert_eq!(post(&app, "/search", json!({"query": "x", "mode": "nope"})).0, 400);

    let (_, cards) = post(&app, "/distilled/search", json!({"query": "429", "compact": true}));
    assert_eq!(cards["compact"], true);
    assert!(cards["results"][0]["failed_approaches"][0].as_str().unwrap().contains("didn't work"));
    let (_, errors) = post(&app, "/errors/search", json!({"query": "HTTP 429", "compact": true}));
    assert_eq!(errors["count"], 1);
    let (_, thread) = get(&app, "/thread/thr-1?messages_only=1&compact=1");
    assert_eq!(thread["compact"], true);
    assert_eq!(thread["count"], 2);
    let (_, analytics) = get(&app, "/analytics/models?days=3650&compact=1");
    assert_eq!(analytics["compact"], true);
    let (status, audit) = get(&app, "/audit?days=90&compact=1");
    assert_eq!(status, 200);
    assert!(audit.get("compliance").is_some());

    let (status, brief) = post(&app, "/brief", json!({"project": "DemoApp", "query": "HTTP 429 backoff"}));
    assert_eq!(status, 200);
    assert_eq!(brief["compact"], true);
    assert!(brief.get("fallback").is_none());
    assert_eq!(brief["distilled"][0]["failed"].as_array().unwrap().len(), 1);
    assert!(brief["error_fixes"][0]["fix"].as_str().unwrap().contains("retry"));
    assert!(!brief["hits"].as_array().unwrap().is_empty());
    assert_eq!(brief["hot_files"][0], "client.py");
    assert!(serde_json::to_string(&brief).unwrap().len() <= 1100);
    assert_eq!(post(&app, "/brief", json!({})).0, 400);
}

#[test]
fn host_and_origin_guards() {
    let fx = fixture();
    let worker = ingest(&fx);
    let app = state(&fx, worker, "secret-tok");
    let mut evil = auth();
    evil.push(("Origin".into(), "https://evil.example".into()));
    assert_eq!(app.handle("POST", "/search", &evil, br#"{"query":"x"}"#).status, 403);
    let mut same = auth();
    same.push(("Origin".into(), "http://127.0.0.1:8742".into()));
    assert_eq!(app.handle("POST", "/search", &same, br#"{"query":"x","mode":"fts"}"#).status, 200);
    let foreign = vec![
        ("Authorization".into(), "Bearer secret-tok".into()),
        ("Host".into(), "attacker.example".into()),
        ("Origin".into(), "https://attacker.example".into()),
    ];
    assert_eq!(app.handle("GET", "/projects", &foreign, b"").status, 403);
    assert!(http::constant_time_eq(b"abc", b"abc"));
    assert!(!http::constant_time_eq(b"abc", b"abd"));
}

#[test]
fn search_cache_invalidates_after_ingest() {
    let fx = fixture();
    let worker = ingest(&fx);
    let app = state(&fx, Arc::clone(&worker), "");
    let (_, first) = post(&app, "/search", json!({"query": "pagination", "mode": "fts"}));
    assert_eq!(first["count"], 0);
    let dir = fx.settings.chunks_dir().join("gen-20260101T000000Z-000001/2026-01-02");
    std::fs::create_dir_all(&dir).unwrap();
    let record = json!({"seq": 4, "chunk_id": "msg:4", "content_sha256": "h4", "kind": "assistant_message", "thread_id": "thr-2",
                        "project_title": "DemoApp", "text": "Implemented cursor pagination for the export API.", "created_at": "2026-01-02T10:00:00Z"});
    std::fs::write(dir.join("chunks-00002.jsonl.zst"), zstd_compat::compress(record.to_string().as_bytes(), 3).unwrap()).unwrap();
    worker.ingest_once(true).unwrap();
    let (_, second) = post(&app, "/search", json!({"query": "pagination", "mode": "fts"}));
    assert_eq!(second["count"], 1);
}

#[test]
fn real_http_listener_serves_requests() {
    let fx = fixture();
    let worker = ingest(&fx);
    let app = Arc::new(state(&fx, worker, ""));
    let (server, _threads) = http::serve(app, "127.0.0.1:0", 2).unwrap();
    let port = server.server_addr().to_ip().unwrap().port();
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(stream, "GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n").unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200"));
    assert!(response.contains("\"status\": \"ok\""));
    server.unblock();
}

#[test]
fn server_store_enforces_private_dir_and_db_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("tabularium-data");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::set_permissions(&data_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let db_path = data_dir.join("memory.sqlite");
    let idx_path = data_dir.join("vectors.usearch");
    let _store = MemoryStore::open(&db_path, &idx_path, 512).unwrap();
    assert_eq!(std::fs::metadata(&data_dir).unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(std::fs::metadata(&db_path).unwrap().permissions().mode() & 0o777, 0o600);
}

fn delegation_record(seq: i64, outcome: &str, duration: f64, project: &str) -> Value {
    let created = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let text = json!({
        "route_id": format!("rt_{}", "a".repeat(26)), "project_id": "proj-secret", "parent_thread_id": "thr-parent",
        "role": "implementer", "provider": "claudeAgent", "model": "claude-sonnet-5-5",
        "duration_sec": duration, "retry_count": 0, "outcome": outcome,
    })
    .to_string();
    json!({"seq": seq, "chunk_id": format!("t3:delegation:{seq}"), "content_sha256": format!("d{seq}"), "kind": "delegation_outcome",
           "thread_id": "thr-parent", "project_title": project, "provider": "claudeAgent", "model": "claude-sonnet-5-5",
           "status": outcome, "text": text, "created_at": created})
}

#[test]
fn routing_endpoint_aggregates_delegation_outcomes_without_text_or_project_names() {
    let fx = fixture();
    write_segment(
        &fx.settings,
        &[
            delegation_record(1, "accepted", 100.0, "SecretProject"),
            delegation_record(2, "accepted", 300.0, "SecretProject"),
            delegation_record(3, "rework_required", 200.0, "SecretProject"),
            delegation_record(4, "infrastructure_failure", 5.0, "OtherProject"),
        ],
    );
    let worker = SyncWorker::new(fx.settings.clone(), Arc::clone(&fx.store), Arc::clone(&fx.embedder));
    worker.ingest_once(true).unwrap();
    let app = state(&fx, worker, "secret-tok");
    assert_eq!(app.handle("GET", "/analytics/routing", &[], b"").status, 401);

    let (status, report) = get(&app, "/analytics/routing?since_days=30");
    assert_eq!(status, 200);
    let group = &report["groups"][0];
    assert_eq!(report["groups"].as_array().unwrap().len(), 1);
    assert_eq!(group["n"], 4);
    assert_eq!(group["accepted"], 2);
    assert_eq!(group["rework_required"], 1);
    assert_eq!(group["infrastructure_failure"], 1);
    assert_eq!(group["median_duration_sec"].as_f64(), Some(150.0));
    let rendered = serde_json::to_string(&report).unwrap();
    for forbidden in ["SecretProject", "OtherProject", "proj-secret", "thr-parent", "rt_"] {
        assert!(!rendered.contains(forbidden), "leaked {forbidden}");
    }

    let (_, scoped) = get(&app, "/analytics/routing?since_days=30&project=SecretProject");
    assert_eq!(scoped["groups"][0]["n"], 3);
    assert_eq!(scoped["project"], "SecretProject");
    assert_eq!(get(&app, "/analytics/routing?since_days=abc").0, 400);

    let (_, analytics) = get(&app, "/analytics/models?days=30");
    assert!(analytics["models"].as_array().unwrap().is_empty());
    let (_, searched) = post(&app, "/search", json!({"query": "implementer accepted", "mode": "fts"}));
    assert!(!searched["results"].as_array().unwrap().is_empty());
    let top_kinds: Vec<&str> = searched["results"].as_array().unwrap().iter().map(|hit| hit["kind"].as_str().unwrap_or("")).collect();
    assert!(top_kinds.iter().all(|kind| *kind == "delegation_outcome"));
}

fn parent_delegation_chunk(seq: i64, thread_id: &str) -> Value {
    let mut record = delegation_record(seq, "accepted", 100.0, "DemoApp");
    record["thread_id"] = json!(thread_id);
    record["provider"] = json!("demo");
    record["model"] = json!("demo-model");
    record["run_id"] = json!(format!("delegation-run-{seq}"));
    record
}

#[test]
fn delegation_outcome_rows_do_not_change_analytics_thread_views_or_distillation() {
    let fx = fixture();
    let mut records = demo_records();
    records.push(parent_delegation_chunk(4, "thr-delegating-parent"));
    records.push(parent_delegation_chunk(5, "thr-1"));
    write_segment(&fx.settings, &records);
    let worker = SyncWorker::new(fx.settings.clone(), Arc::clone(&fx.store), Arc::clone(&fx.embedder));
    worker.ingest_once(true).unwrap();
    let app = state(&fx, worker, "secret-tok");

    let (_, analytics) = get(&app, "/analytics/models?days=3650");
    let models = analytics["models"].as_array().unwrap();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0]["runs"], 1);
    assert_eq!(models[0]["threads"], 1);
    assert_eq!(models[0]["tool_calls"], 1);
    assert_eq!(models[0]["tool_failures"], 1);
    assert!(analytics["by_project"].as_array().unwrap().iter().all(|row| row["runs"].as_i64().unwrap() >= 1));

    assert!(fx.store.get_thread("thr-delegating-parent", 200, false).unwrap().is_empty());
    assert!(fx.store.get_thread("thr-delegating-parent", 200, true).unwrap().is_empty());
    let all_thread_rows = fx.store.get_thread("thr-1", 200, false).unwrap();
    assert_eq!(all_thread_rows.len(), 3);
    assert!(all_thread_rows.iter().all(|row| row["kind"] != "delegation_outcome"));
    assert_eq!(fx.store.get_thread("thr-1", 200, true).unwrap().len(), 2);

    let cards = intelligence::search_distilled(&fx.store, "", 20, "", "").unwrap();
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0]["thread_id"], "thr-1");
    let models_in_card = serde_json::to_string(&cards[0]["models"]).unwrap();
    assert_eq!(models_in_card.matches("demo-model").count(), 1);

    let (_, audit) = get(&app, "/audit?days=90");
    assert_eq!(audit["chunks_in_window"], 0);
}
