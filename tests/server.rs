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

fn experiment_records() -> Vec<Value> {
    vec![
        json!({"seq": 1, "chunk_id": "fornax:exp:job-code", "content_sha256": "e1", "kind": "colab_experiment", "thread_id": "thr-exp",
               "project_title": "proj-a", "provider": "colab", "tool_name": "fornax", "status": "failed",
               "text": "[colab_experiment] fornax (failed)\nFailure category: code\nDiagnosis: CUDA out of memory\nHint: halve the batch size",
               "created_at": "2026-01-01T10:00:00Z"}),
        json!({"seq": 2, "chunk_id": "fornax:exp:job-lost", "content_sha256": "e2", "kind": "colab_experiment", "thread_id": "thr-exp",
               "project_title": "proj-a", "provider": "colab", "tool_name": "fornax", "status": "session_lost",
               "text": "[colab_experiment] fornax (session_lost)\nFailure category: infrastructure\nAccelerator: A100\nDuration: 900.0",
               "created_at": "2026-01-01T10:05:00Z"}),
        json!({"seq": 3, "chunk_id": "fornax:exp:job-ok", "content_sha256": "e3", "kind": "colab_experiment", "thread_id": "thr-exp",
               "project_title": "proj-a", "provider": "colab", "tool_name": "fornax", "status": "completed",
               "text": "[colab_experiment] fornax (completed)\nAccelerator: A100", "created_at": "2026-01-01T10:10:00Z"}),
    ]
}

#[test]
fn session_lost_experiments_surface_in_error_search_as_infrastructure() {
    let fx = fixture();
    write_segment(&fx.settings, &experiment_records());
    let worker = SyncWorker::new(fx.settings.clone(), Arc::clone(&fx.store), Arc::clone(&fx.embedder));
    worker.ingest_once(true).unwrap();

    let all = intelligence::search_error_fixes(&fx.store, "", 10, "").unwrap();
    assert_eq!(all.len(), 2, "completed runs are not errors: {all:?}");
    let lost = all.iter().find(|fix| fix["signature"] == "session_lost").expect("session_lost is indexed");
    assert_eq!(lost["category"], "infrastructure");
    assert!(lost["fix"].as_str().unwrap().contains("not a code failure"));
    let code = all.iter().find(|fix| fix["category"] == "code").expect("code failure is indexed");
    assert!(code["error"].as_str().unwrap().contains("CUDA out of memory"));

    let found = intelligence::search_error_fixes(&fx.store, "infrastructure", 5, "").unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0]["category"], "infrastructure");

    let app = state(&fx, Arc::clone(&worker), "secret-tok");
    let (_, compact) = post(&app, "/errors/search", json!({"query": "infrastructure", "compact": true}));
    assert_eq!(compact["results"][0]["category"], "infrastructure");
    let (_, compact_code) = post(&app, "/errors/search", json!({"query": "CUDA", "compact": true}));
    assert!(compact_code["results"][0].get("category").is_none());
}

#[test]
fn error_fix_index_migrates_a_legacy_table_without_category() {
    let fx = fixture();
    write_segment(&fx.settings, &experiment_records());
    {
        let inner = fx.store.lock();
        inner
            .con
            .execute_batch(
                "drop table error_fixes;
                create table error_fixes(
                    fix_id integer primary key autoincrement, signature text not null, project_title text,
                    thread_id text not null, error_seq int not null unique, fix_seq int, created_at text,
                    tool_name text, error_snippet text not null, fix_summary text not null, files_changed text
                );
                insert into error_fixes(signature, project_title, thread_id, error_seq, created_at, tool_name, error_snippet, fix_summary)
                values('old sig', 'proj-a', 'thr-old', 900, '2025-01-01T00:00:00Z', 'bash', 'old error', 'old fix');",
            )
            .unwrap();
    }
    let worker = SyncWorker::new(fx.settings.clone(), Arc::clone(&fx.store), Arc::clone(&fx.embedder));
    worker.ingest_once(true).unwrap();
    let all = intelligence::search_error_fixes(&fx.store, "", 10, "").unwrap();
    assert!(all.iter().any(|fix| fix["signature"] == "old sig" && fix["category"] == "code"));
    assert!(all.iter().any(|fix| fix["category"] == "infrastructure"));
}

fn legacy_error_fixes_table(fx: &Fixture) {
    let inner = fx.store.lock();
    inner
        .con
        .execute_batch(
            "drop table error_fixes;
            drop table error_fixes_fts;
            create table error_fixes(
                fix_id integer primary key autoincrement, signature text not null, project_title text,
                thread_id text not null, error_seq int not null unique, fix_seq int, created_at text,
                tool_name text, error_snippet text not null, fix_summary text not null, files_changed text
            );
            create virtual table error_fixes_fts using fts5(
                error_seq unindexed, signature, project_title, tool_name, error_snippet, fix_summary, files_changed,
                tokenize='unicode61'
            );
            delete from meta where key='experiment_failures_backfill_v1';",
        )
        .unwrap();
}

#[test]
fn category_migration_keeps_the_intelligence_watermark_and_backfills_only_experiment_failures() {
    let fx = fixture();
    write_segment(&fx.settings, &experiment_records());
    let worker = SyncWorker::new(fx.settings.clone(), Arc::clone(&fx.store), Arc::clone(&fx.embedder));
    worker.ingest_once(true).unwrap();
    let watermark = fx.store.get_meta("intelligence_max_seq").unwrap().expect("watermark set by ingest");

    legacy_error_fixes_table(&fx);
    {
        let inner = fx.store.lock();
        intelligence::ensure_intelligence_schema(&inner.con).unwrap();
    }
    assert_eq!(fx.store.get_meta("intelligence_max_seq").unwrap(), Some(watermark));
    let restored = intelligence::search_error_fixes(&fx.store, "", 10, "").unwrap();
    assert_eq!(restored.len(), 2, "{restored:?}");
    assert!(restored.iter().any(|fix| fix["category"] == "infrastructure"));
    assert!(restored.iter().any(|fix| fix["category"] == "code"));
}

#[test]
fn experiment_failure_backfill_runs_once_per_marker() {
    let fx = fixture();
    write_segment(&fx.settings, &experiment_records());
    let worker = SyncWorker::new(fx.settings.clone(), Arc::clone(&fx.store), Arc::clone(&fx.embedder));
    worker.ingest_once(true).unwrap();
    assert!(fx.store.get_meta(intelligence::EXPERIMENT_FAILURE_BACKFILL_KEY).unwrap().is_some());
    {
        let inner = fx.store.lock();
        inner.con.execute("delete from error_fixes where signature = 'session_lost'", []).unwrap();
        intelligence::ensure_intelligence_schema(&inner.con).unwrap();
    }
    let after = intelligence::search_error_fixes(&fx.store, "", 10, "").unwrap();
    assert!(after.iter().all(|fix| fix["signature"] != "session_lost"), "marker must stop a second backfill: {after:?}");
}
